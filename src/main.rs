// hep-deploy — deployment manager for the hep ecosystem
// Rust edition — full parity with the C version
//
// COMMANDS:
//   init       create .hep-deploy.json config
//   push [-v]  deploy current commit to target
//   rollback [n]  roll back n successful deploys (default: 1)
//   status     show current deploy + last result
//   history    full deploy log table
//   logs [n]   show step output from deploy #n (default: last)
//   list       show config + releases on disk
//   serve      webhook listener on port 7074 — POST /deploy triggers push
//
// CONFIG FILE:  .hep-deploy.json
//   {
//     "name": "myapp",
//     "target": "/srv/myapp",
//     "type": "script",          // script | systemd | web | static
//     "keep": 5,                 // releases to keep on disk
//     "pre_deploy": "...",       // optional shell command
//     "post_deploy": "...",      // optional shell command
//     "steps": ["make", "./deploy.sh"]
//   }
//
// STORAGE LAYOUT:
//   .hep-deploy/
//     id_counter         monotonic integer
//     deploys.log        pipe-separated deploy records
//     logs/<n>.log       step output per deploy
//
//   <target>/
//     releases/<timestamp>/  each release is a full copy
//     current -> releases/<latest>   symlink to active release

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write, BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs as unix_fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flate2::read::ZlibDecoder;
use chrono::{Local, TimeZone};

// ════════════════════════════════════════════════════════════════════════════
// CONSTANTS
// ════════════════════════════════════════════════════════════════════════════

const DEPLOY_CONFIG:  &str = ".hep-deploy.json";
const DEPLOY_LOG_DIR: &str = ".hep-deploy";
const DEPLOY_PORT:    u16  = 7074;

// ════════════════════════════════════════════════════════════════════════════
// CONFIG
// ════════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone, Default)]
struct DeployConfig {
    name:        String,
    target:      String,
    deploy_type: String,   // script | systemd | web | static
    keep:        usize,
    steps:       Vec<String>,
    pre_deploy:  String,
    post_deploy: String,
}

impl DeployConfig {
    fn read(path: &Path) -> Option<Self> {
        let text = fs::read_to_string(path).ok()?;
        let target = json_str(&text, "target")?;
        if target.is_empty() { return None; }
        let keep = json_str(&text, "keep")
            .and_then(|s| s.parse().ok()).unwrap_or(5);
        Some(DeployConfig {
            name:        json_str(&text, "name").unwrap_or_default(),
            target,
            deploy_type: json_str(&text, "type").unwrap_or_else(|| "script".into()),
            keep:        if keep == 0 { 5 } else { keep },
            steps:       json_str_array(&text, "steps"),
            pre_deploy:  json_str(&text, "pre_deploy").unwrap_or_default(),
            post_deploy: json_str(&text, "post_deploy").unwrap_or_default(),
        })
    }

    fn write(&self, path: &Path) -> io::Result<()> {
        let mut f = File::create(path)?;
        writeln!(f, "{{")?;
        writeln!(f, "  \"name\": \"{}\",",   json_escape(&self.name))?;
        writeln!(f, "  \"target\": \"{}\",", json_escape(&self.target))?;
        writeln!(f, "  \"type\": \"{}\",",
            if self.deploy_type.is_empty() { "script" } else { &self.deploy_type })?;
        writeln!(f, "  \"keep\": {},",       self.keep)?;
        if !self.pre_deploy.is_empty() {
            writeln!(f, "  \"pre_deploy\": \"{}\",", json_escape(&self.pre_deploy))?;
        }
        if !self.post_deploy.is_empty() {
            writeln!(f, "  \"post_deploy\": \"{}\",", json_escape(&self.post_deploy))?;
        }
        if self.steps.is_empty() {
            writeln!(f, "  \"steps\": []")?;
        } else {
            writeln!(f, "  \"steps\": [")?;
            for (i, s) in self.steps.iter().enumerate() {
                let comma = if i + 1 < self.steps.len() { "," } else { "" };
                writeln!(f, "    \"{}\"{}",  json_escape(s), comma)?;
            }
            writeln!(f, "  ]")?;
        }
        writeln!(f, "}}")?;
        Ok(())
    }

    fn print(&self) {
        println!("name    : {}", self.name);
        println!("target  : {}", self.target);
        println!("type    : {}", if self.deploy_type.is_empty() { "script" } else { &self.deploy_type });
        println!("keep    : {} releases", self.keep);
        if !self.pre_deploy.is_empty()  { println!("pre     : {}", self.pre_deploy); }
        if !self.post_deploy.is_empty() { println!("post    : {}", self.post_deploy); }
        if !self.steps.is_empty() {
            println!("steps   :");
            for (i, s) in self.steps.iter().enumerate() {
                println!("  {}. {}", i+1, s);
            }
        }
    }
}

// ════════════════════════════════════════════════════════════════════════════
// DEPLOY RECORD
// ════════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone, PartialEq)]
enum DeployStatus { Ok, Failed, RolledBack }

impl DeployStatus {
    fn from_int(n: i32) -> Self {
        match n { 0 => Self::Ok, 2 => Self::RolledBack, _ => Self::Failed }
    }
    fn to_int(&self) -> i32 {
        match self { Self::Ok => 0, Self::Failed => 1, Self::RolledBack => 2 }
    }
    fn label(&self) -> &'static str {
        match self { Self::Ok => "ok", Self::Failed => "failed", Self::RolledBack => "rolled back" }
    }
    fn color(&self) -> &'static str {
        match self {
            Self::Ok          => "\x1b[32m",
            Self::Failed      => "\x1b[31m",
            Self::RolledBack  => "\x1b[33m",
        }
    }
}

#[derive(Debug, Clone)]
struct DeployRecord {
    id:          u32,
    commit:      String,
    branch:      String,
    author:      String,
    message:     String,
    deployed_at: u64,
    status:      DeployStatus,
    duration_s:  f64,
    release_dir: String,
}

// ════════════════════════════════════════════════════════════════════════════
// JSON HELPERS
// ════════════════════════════════════════════════════════════════════════════

fn json_str(json: &str, key: &str) -> Option<String> {
    let search = format!("\"{}\"", key);
    let pos = json.find(&search)?;
    let rest = json[pos + search.len()..].trim_start_matches(|c: char| {
        c == ' ' || c == ':' || c == '\n' || c == '\r'
    });
    if rest.starts_with('"') {
        let inner = &rest[1..];
        let mut out = String::new();
        let mut chars = inner.chars().peekable();
        loop {
            match chars.next() {
                None | Some('"') => break,
                Some('\\') => match chars.next() {
                    Some('"')  => out.push('"'),
                    Some('n')  => out.push('\n'),
                    Some('\\') => out.push('\\'),
                    Some(c)    => { out.push('\\'); out.push(c); }
                    None       => break,
                },
                Some(c) => out.push(c),
            }
        }
        Some(out)
    } else {
        // bare number
        let end = rest.find(|c: char| c == ',' || c == '}' || c == '\n')
            .unwrap_or(rest.len());
        let v = rest[..end].trim().to_string();
        if v.is_empty() { None } else { Some(v) }
    }
}

fn json_str_array(json: &str, key: &str) -> Vec<String> {
    let search = format!("\"{}\"", key);
    let pos = match json.find(&search) { Some(p) => p, None => return vec![] };
    let rest = &json[pos + search.len()..];
    let start = match rest.find('[') { Some(p) => p, None => return vec![] };
    let inner = &rest[start+1..];
    let end = match inner.find(']') { Some(p) => p, None => return vec![] };
    let arr = &inner[..end];
    // parse quoted strings properly
    let mut out = Vec::new();
    let mut chars = arr.chars().peekable();
    loop {
        // skip whitespace and commas
        while chars.peek().map(|c| *c == ' ' || *c == '\n' || *c == '\r' || *c == ',').unwrap_or(false) {
            chars.next();
        }
        match chars.next() {
            None => break,
            Some('"') => {
                let mut s = String::new();
                loop {
                    match chars.next() {
                        None | Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some('"')  => s.push('"'),
                            Some('n')  => s.push('\n'),
                            Some('\\') => s.push('\\'),
                            Some(c)    => { s.push('\\'); s.push(c); }
                            None       => break,
                        },
                        Some(c) => s.push(c),
                    }
                }
                out.push(s);
            }
            _ => {}
        }
    }
    out
}

fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
}

// ════════════════════════════════════════════════════════════════════════════
// FORMATTING HELPERS
// ════════════════════════════════════════════════════════════════════════════

fn fmt_duration(s: f64) -> String {
    if s < 1.0       { format!("{:.0}ms", s * 1000.0) }
    else if s < 60.0 { format!("{:.1}s", s) }
    else             { format!("{:.0}m{:.0}s", s / 60.0, s % 60.0) }
}

fn fmt_rel_time(ts: u64) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let diff = now.saturating_sub(ts) as i64;
    if diff < 60         { format!("{}s ago", diff) }
    else if diff < 3600  { format!("{}m ago", diff / 60) }
    else if diff < 86400 { format!("{}h ago", diff / 3600) }
    else if diff < 86400 * 30 { format!("{}d ago", diff / 86400) }
    else {
        Local.timestamp_opt(ts as i64, 0).single()
            .map(|d| d.format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| "—".into())
    }
}

fn now_ts() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

// ════════════════════════════════════════════════════════════════════════════
// REPO HELPERS
// ════════════════════════════════════════════════════════════════════════════

fn find_repo_root() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut cur = cwd.clone();
    for _ in 0..20 {
        if cur.join(".hep").exists() { return cur; }
        match cur.parent() {
            Some(p) if p != cur => cur = p.to_path_buf(),
            _ => break,
        }
    }
    cwd
}

fn read_head(repo_root: &Path) -> (String, String) {
    // returns (commit_sha, branch_name)
    let head_path = repo_root.join(".hep/HEAD");
    let content = fs::read_to_string(&head_path).unwrap_or_default();
    let content = content.trim();
    if let Some(ref_path) = content.strip_prefix("ref: ") {
        let branch = ref_path.rsplit('/').next().unwrap_or("main").to_string();
        let sha = fs::read_to_string(repo_root.join(".hep").join(ref_path))
            .unwrap_or_default().trim().to_string();
        (sha, branch)
    } else {
        (content.to_string(), "detached".to_string())
    }
}

fn read_commit_info(repo_root: &Path, sha: &str) -> (String, String) {
    // returns (author, message)
    if sha.len() < 4 { return (String::new(), String::new()); }
    let obj_path = repo_root.join(".hep/objects").join(&sha[..2]).join(&sha[2..]);
    let compressed = match fs::read(&obj_path) { Ok(d) => d, Err(_) => return (String::new(), String::new()) };
    let mut dec = ZlibDecoder::new(compressed.as_slice());
    let mut data = Vec::new();
    if dec.read_to_end(&mut data).is_err() { return (String::new(), String::new()); }
    let text = String::from_utf8_lossy(&data).to_string();

    let mut author = String::new();
    let mut message = String::new();
    let mut in_body = false;

    for line in text.lines() {
        if in_body {
            if message.is_empty() { message = line.to_string(); }
        } else if line.is_empty() {
            in_body = true;
        } else if let Some(v) = line.strip_prefix("author ") {
            author = if let Some(lt) = v.find('<') {
                v[..lt].trim().to_string()
            } else {
                v.split_whitespace().next().unwrap_or("").to_string()
            };
        }
    }
    (author, message)
}

// ════════════════════════════════════════════════════════════════════════════
// DEPLOY ID COUNTER
// ════════════════════════════════════════════════════════════════════════════

fn next_deploy_id(repo_root: &Path) -> u32 {
    let dir = repo_root.join(DEPLOY_LOG_DIR);
    fs::create_dir_all(&dir).unwrap_or(());
    let counter_path = dir.join("id_counter");
    let id: u32 = fs::read_to_string(&counter_path)
        .ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0) + 1;
    let _ = fs::write(&counter_path, format!("{}\n", id));
    id
}

// ════════════════════════════════════════════════════════════════════════════
// HISTORY STORAGE
// ════════════════════════════════════════════════════════════════════════════

fn history_path(repo_root: &Path) -> PathBuf {
    repo_root.join(DEPLOY_LOG_DIR).join("deploys.log")
}

fn log_dir(repo_root: &Path) -> PathBuf {
    repo_root.join(DEPLOY_LOG_DIR).join("logs")
}

fn record_save(repo_root: &Path, r: &DeployRecord) {
    let dir = repo_root.join(DEPLOY_LOG_DIR);
    fs::create_dir_all(&dir).unwrap_or(());
    let mut f = OpenOptions::new().create(true).append(true)
        .open(history_path(repo_root)).unwrap();
    // escape newlines in message
    let emsg = r.message.replace('\n', "\\n");
    writeln!(f, "{}|{}|{}|{}|{}|{}|{}|{:.6}|{}",
        r.id, r.commit, r.branch, r.author, emsg,
        r.deployed_at, r.status.to_int(), r.duration_s, r.release_dir
    ).unwrap();
}

fn history_load(repo_root: &Path) -> Vec<DeployRecord> {
    let path = history_path(repo_root);
    let text = match fs::read_to_string(&path) { Ok(t) => t, Err(_) => return vec![] };
    let mut records = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.splitn(9, '|').collect();
        if parts.len() < 9 { continue; }
        let id: u32 = parts[0].parse().unwrap_or(0);
        let emsg = parts[4].replace("\\n", "\n");
        let msg_line = emsg.lines().next().unwrap_or("").to_string();
        records.push(DeployRecord {
            id,
            commit:      parts[1].to_string(),
            branch:      parts[2].to_string(),
            author:      parts[3].to_string(),
            message:     msg_line,
            deployed_at: parts[5].parse().unwrap_or(0),
            status:      DeployStatus::from_int(parts[6].parse().unwrap_or(1)),
            duration_s:  parts[7].parse().unwrap_or(0.0),
            release_dir: parts[8].to_string(),
        });
    }
    records
}

// ════════════════════════════════════════════════════════════════════════════
// RELEASE MANAGEMENT
// ════════════════════════════════════════════════════════════════════════════

fn copy_files(repo_root: &Path, release_dir: &Path) -> bool {
    fs::create_dir_all(release_dir).unwrap_or(());
    // try rsync first, fall back to tar
    let rsync_ok = Command::new("rsync")
        .args([
            "-a",
            "--exclude=.hep/",
            "--exclude=.hep-deploy/",
            "--exclude=.hep-deploy.json",
            "--exclude=hep-pkg.json",
            &format!("{}/", repo_root.to_string_lossy()),
            &format!("{}/", release_dir.to_string_lossy()),
        ])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    if rsync_ok { return true; }

    // fallback: tar pipe
    let tar_status = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(
            "cd '{}' && tar --exclude=.hep --exclude=.hep-deploy \
             --exclude=.hep-deploy.json --exclude=hep-pkg.json \
             -cf - . | tar -xf - -C '{}'",
            repo_root.to_string_lossy(),
            release_dir.to_string_lossy()
        ))
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    tar_status
}

fn set_current_symlink(target: &Path, release_dir: &Path) -> io::Result<()> {
    let current = target.join("current");
    let tmp = target.join("current.new");
    let _ = fs::remove_file(&tmp);
    unix_fs::symlink(release_dir, &tmp)?;
    fs::rename(&tmp, &current)?;
    Ok(())
}

fn prune_releases(target: &Path, keep: usize) -> usize {
    let releases_dir = target.join("releases");
    let mut names: Vec<String> = match fs::read_dir(&releases_dir) {
        Ok(rd) => rd.filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| !n.starts_with('.'))
            .collect(),
        Err(_) => return 0,
    };
    names.sort();  // timestamp names → ascending = oldest first
    let to_delete = names.len().saturating_sub(keep);
    for name in &names[..to_delete] {
        let path = releases_dir.join(name);
        let _ = fs::remove_dir_all(&path);
    }
    to_delete
}

// ════════════════════════════════════════════════════════════════════════════
// RUN STEPS
// ════════════════════════════════════════════════════════════════════════════

fn run_steps(cfg: &DeployConfig, release_dir: &Path, log_file: &Path) -> bool {
    let mut log = File::create(log_file)
        .unwrap_or_else(|_| File::create("/dev/null").unwrap());

    // pre_deploy
    if !cfg.pre_deploy.is_empty() {
        let _ = writeln!(log, "=== pre_deploy ===");
        let ok = run_cmd_in(&cfg.pre_deploy, release_dir, log_file);
        if !ok {
            let _ = writeln!(log, "pre_deploy failed");
            return false;
        }
    }

    for (i, step) in cfg.steps.iter().enumerate() {
        let _ = writeln!(log, "\n=== step {}: {} ===", i+1, step);
        println!("    step {}: {}", i+1, step);
        let ok = run_cmd_in(step, release_dir, log_file);
        if !ok {
            let _ = writeln!(log, "\nstep {} failed", i+1);
            return false;
        }
    }

    // post_deploy
    if !cfg.post_deploy.is_empty() {
        let _ = writeln!(log, "\n=== post_deploy ===");
        let ok = run_cmd_in(&cfg.post_deploy, release_dir, log_file);
        if !ok {
            let _ = writeln!(log, "post_deploy failed");
            return false;
        }
    }

    true
}

fn run_cmd_in(cmd: &str, dir: &Path, log_file: &Path) -> bool {
    let log = OpenOptions::new().create(true).append(true).open(log_file)
        .unwrap_or_else(|_| OpenOptions::new().write(true).open("/dev/null").unwrap());
    let err_log = log.try_clone().unwrap_or_else(|_|
        OpenOptions::new().write(true).open("/dev/null").unwrap());
    Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(dir)
        .stdout(log)
        .stderr(err_log)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

// ════════════════════════════════════════════════════════════════════════════
// CORE DEPLOY LOGIC
// ════════════════════════════════════════════════════════════════════════════

fn do_deploy(cfg: &DeployConfig, repo_root: &Path, verbose: bool) -> bool {
    let (commit, branch) = read_head(repo_root);
    if commit.is_empty() {
        eprintln!("push: no commits found — run 'hep wave' first");
        return false;
    }
    let (author, message) = read_commit_info(repo_root, &commit);

    println!("deploying {}", cfg.name);
    println!("  commit : {:.12} ({})", commit, branch);
    println!("  target : {}", cfg.target);
    println!("  steps  : {}\n", cfg.steps.len());

    let target = Path::new(&cfg.target);
    let releases_dir = target.join("releases");
    if let Err(e) = fs::create_dir_all(&releases_dir) {
        eprintln!("push: cannot create target dir '{}': {}", cfg.target, e);
        return false;
    }

    // release dir named by nanosecond timestamp
    let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let release_name = format!("{}-{:09}", ts.as_secs(), ts.subsec_nanos());
    let release_dir = releases_dir.join(&release_name);

    // copy files
    print!("  copying files...");
    io::stdout().flush().unwrap();
    if !copy_files(repo_root, &release_dir) {
        println!(" failed");
        eprintln!("push: file copy failed");
        return false;
    }
    println!(" done");

    // prepare log
    fs::create_dir_all(log_dir(repo_root)).unwrap_or(());
    let id = next_deploy_id(repo_root);
    let log_file = log_dir(repo_root).join(format!("{}.log", id));

    // run steps
    let start = Instant::now();
    let steps_ok = if cfg.steps.is_empty() && cfg.pre_deploy.is_empty() && cfg.post_deploy.is_empty() {
        true
    } else {
        println!("  running steps...");
        run_steps(cfg, &release_dir, &log_file)
    };
    let duration = start.elapsed().as_secs_f64();

    let rec = DeployRecord {
        id,
        commit: commit.clone(),
        branch: branch.clone(),
        author,
        message: message.clone(),
        deployed_at: now_ts(),
        status: if steps_ok { DeployStatus::Ok } else { DeployStatus::Failed },
        duration_s: duration,
        release_dir: release_dir.to_string_lossy().to_string(),
    };

    if !steps_ok {
        record_save(repo_root, &rec);
        println!("\n\x1b[31mfailed\x1b[0m deploy #{} in {}", id, fmt_duration(duration));
        println!("  logs: hep-deploy logs {}", id);
        let _ = fs::remove_dir_all(&release_dir);
        return false;
    }

    if let Err(e) = set_current_symlink(target, &release_dir) {
        eprintln!("push: failed to update 'current' symlink: {}", e);
        record_save(repo_root, &rec);
        return false;
    }

    record_save(repo_root, &rec);
    let pruned = prune_releases(target, cfg.keep);

    println!("\n\x1b[32mdeployed\x1b[0m #{} in {}", id, fmt_duration(duration));
    println!("  {:.12} — {}", commit, if message.is_empty() { "(no message)" } else { &message });
    println!("  {}/current → {}", cfg.target, release_dir.display());
    if pruned > 0 { println!("  pruned {} old release{}", pruned, if pruned==1{""} else {"s"}); }

    if verbose {
        println!("\nstep output:");
        if let Ok(text) = fs::read_to_string(&log_file) { print!("{}", text); }
    }

    true
}

// ════════════════════════════════════════════════════════════════════════════
// COMMANDS
// ════════════════════════════════════════════════════════════════════════════

fn cmd_init() {
    if Path::new(DEPLOY_CONFIG).exists() {
        println!("init: {} already exists", DEPLOY_CONFIG);
        std::process::exit(1);
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let name = cwd.file_name().map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "myapp".into());
    let target = format!("/srv/{}", name);

    let cfg = DeployConfig {
        name:        name.clone(),
        target,
        deploy_type: "script".into(),
        keep:        5,
        steps:       vec!["make".into()],
        pre_deploy:  String::new(),
        post_deploy: String::new(),
    };
    cfg.write(Path::new(DEPLOY_CONFIG)).unwrap();

    println!("init: created {}\n", DEPLOY_CONFIG);
    println!("edit target, steps, and type, then run 'hep-deploy push'\n");
    println!("types:");
    println!("  script   — run steps, done");
    println!("  systemd  — run steps, then restart service");
    println!("  web      — run steps, reload nginx/apache");
    println!("  static   — copy files to target, done");
}

fn cmd_push(verbose: bool) {
    let repo_root = find_repo_root();
    let cfg = match DeployConfig::read(Path::new(DEPLOY_CONFIG)) {
        Some(c) => c,
        None => {
            eprintln!("push: {} not found — run 'hep-deploy init' first", DEPLOY_CONFIG);
            std::process::exit(1);
        }
    };
    if !do_deploy(&cfg, &repo_root, verbose) { std::process::exit(1); }
}

fn cmd_rollback(steps: usize) {
    let repo_root = find_repo_root();
    let cfg = match DeployConfig::read(Path::new(DEPLOY_CONFIG)) {
        Some(c) => c,
        None => { eprintln!("rollback: {} not found", DEPLOY_CONFIG); std::process::exit(1); }
    };

    let records = history_load(&repo_root);
    let ok_records: Vec<&DeployRecord> = records.iter().rev()
        .filter(|r| r.status == DeployStatus::Ok).collect();

    if ok_records.len() < 2 {
        eprintln!("rollback: no previous successful deploy to roll back to");
        std::process::exit(1);
    }
    if steps >= ok_records.len() {
        eprintln!("rollback: only {} previous deploy{} available",
            ok_records.len()-1, if ok_records.len()-1==1{""} else{"s"});
        std::process::exit(1);
    }

    let current = ok_records[0];
    let target_rec = ok_records[steps];

    if !Path::new(&target_rec.release_dir).exists() {
        eprintln!("rollback: release dir '{}' no longer exists\n  (it may have been pruned)",
            target_rec.release_dir);
        std::process::exit(1);
    }

    println!("rolling back {}", cfg.name);
    println!("  from : #{} {:.12} — {}",
        current.id, current.commit,
        if current.message.is_empty() { "(no message)" } else { &current.message });
    println!("  to   : #{} {:.12} — {}",
        target_rec.id, target_rec.commit,
        if target_rec.message.is_empty() { "(no message)" } else { &target_rec.message });

    if let Err(e) = set_current_symlink(Path::new(&cfg.target), Path::new(&target_rec.release_dir)) {
        eprintln!("rollback: failed to update symlink: {}", e);
        std::process::exit(1);
    }

    let rb = DeployRecord {
        id:          next_deploy_id(&repo_root),
        commit:      target_rec.commit.clone(),
        branch:      target_rec.branch.clone(),
        author:      target_rec.author.clone(),
        message:     format!("rollback to #{}", target_rec.id),
        deployed_at: now_ts(),
        status:      DeployStatus::RolledBack,
        duration_s:  0.0,
        release_dir: target_rec.release_dir.clone(),
    };
    record_save(&repo_root, &rb);

    println!("\n\x1b[33mrolled back\x1b[0m to #{}", target_rec.id);
    println!("  {}/current → {}", cfg.target, target_rec.release_dir);
}

fn cmd_status() {
    let repo_root = find_repo_root();
    let cfg = match DeployConfig::read(Path::new(DEPLOY_CONFIG)) {
        Some(c) => c,
        None => { eprintln!("status: {} not found", DEPLOY_CONFIG); std::process::exit(1); }
    };

    let current_link = Path::new(&cfg.target).join("current");
    let cur_target = fs::read_link(&current_link)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "(none)".into());

    println!("deploy status: {}\n", cfg.name);
    println!("target  : {}", cfg.target);
    println!("current : {}", cur_target);
    println!("keep    : {} releases\n", cfg.keep);

    let records = history_load(&repo_root);
    if records.is_empty() {
        println!("no deploys yet — run 'hep-deploy push'");
        return;
    }

    let latest = records.last().unwrap();
    let tstr = fmt_rel_time(latest.deployed_at);
    let dur  = fmt_duration(latest.duration_s);
    println!("last deploy:");
    println!("  #{:<4}  {}{:<12}\x1b[0m  {:.12}  {}  {}",
        latest.id, latest.status.color(), latest.status.label(),
        latest.commit, tstr, dur);
    println!("         {}\n", if latest.message.is_empty() { "(no message)" } else { &latest.message });

    let releases_dir = Path::new(&cfg.target).join("releases");
    let n = fs::read_dir(&releases_dir).map(|rd| rd.count()).unwrap_or(0);
    println!("{} release{} on disk (max {})", n, if n==1{""} else{"s"}, cfg.keep);
    println!("run 'hep-deploy history' for full log");
}

fn cmd_history() {
    let repo_root = find_repo_root();
    let records = history_load(&repo_root);
    if records.is_empty() {
        println!("history: no deploys yet");
        return;
    }
    println!("{:<4}  {:<12}  {:<12}  {:<10}  {:<8}  {}",
        "#", "status", "commit", "when", "duration", "message");
    println!("{:<4}  {:<12}  {:<12}  {:<10}  {:<8}  {}",
        "────", "────────────", "────────────",
        "──────────", "────────", "───────────────────");
    for r in records.iter().rev() {
        let tstr = fmt_rel_time(r.deployed_at);
        let dur  = fmt_duration(r.duration_s);
        let short_msg: String = r.message.chars().take(39).collect();
        println!("{:<4}  {}{:<12}\x1b[0m  {:.12}  {:<10}  {:<8}  {}",
            r.id, r.status.color(), r.status.label(),
            r.commit, tstr, dur, short_msg);
    }
}

fn cmd_logs(deploy_id: Option<u32>) {
    let repo_root = find_repo_root();
    let id = if let Some(i) = deploy_id {
        i
    } else {
        let records = history_load(&repo_root);
        match records.last() {
            Some(r) => r.id,
            None    => { eprintln!("logs: no deploys found"); std::process::exit(1); }
        }
    };

    let log_file = log_dir(&repo_root).join(format!("{}.log", id));
    if !log_file.exists() {
        eprintln!("logs: no log for deploy #{}", id);
        std::process::exit(1);
    }
    println!("=== deploy #{} log ===", id);
    print!("{}", fs::read_to_string(&log_file).unwrap_or_default());
}

fn cmd_list() {
    let repo_root = find_repo_root();
    let cfg = match DeployConfig::read(Path::new(DEPLOY_CONFIG)) {
        Some(c) => c,
        None => { eprintln!("list: {} not found", DEPLOY_CONFIG); std::process::exit(1); }
    };

    println!("deploy target: {}\n", cfg.name);
    cfg.print();

    let releases_dir = Path::new(&cfg.target).join("releases");
    if let Ok(rd) = fs::read_dir(&releases_dir) {
        println!("\nreleases in {}:", releases_dir.display());
        let mut names: Vec<String> = rd.filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| !n.starts_with('.'))
            .collect();
        names.sort_by(|a, b| b.cmp(a)); // descending

        let current = Path::new(&cfg.target).join("current");
        let cur_name = fs::read_link(&current)
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_default();

        for name in &names {
            let marker = if *name == cur_name { "→" } else { " " };
            println!("  {} {}", marker, name);
        }
    }
}

// ════════════════════════════════════════════════════════════════════════════
// WEBHOOK SERVER
// ════════════════════════════════════════════════════════════════════════════

fn handle_webhook(mut stream: TcpStream, cfg: Arc<DeployConfig>, repo_root: Arc<PathBuf>) {
    // minimal HTTP parse
    let mut reader = BufReader::new(&stream as &dyn Read);
    let mut first_line = String::new();
    reader.read_line(&mut first_line).unwrap_or(0);
    let is_deploy_post = first_line.trim_end().starts_with("POST /deploy");

    // drain headers + body
    let mut content_length = 0usize;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).unwrap_or(0) == 0 { break; }
        let h = h.trim();
        if h.is_empty() { break; }
        if h.to_lowercase().starts_with("content-length:") {
            content_length = h[15..].trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    let _ = reader.read_exact(&mut body);

    let (status, body_text) = if is_deploy_post {
        println!("webhook: deploy triggered");
        if do_deploy(&cfg, &repo_root, false) {
            (200, "{\"status\":\"ok\"}\n")
        } else {
            (200, "{\"status\":\"failed\"}\n")
        }
    } else {
        (404, "{\"error\":\"POST /deploy\"}\n")
    };

    let resp = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status,
        if status == 200 { "OK" } else { "Not Found" },
        body_text.len(),
        body_text
    );
    let _ = stream.write_all(resp.as_bytes());
}

fn cmd_serve(port: u16) {
    let repo_root = find_repo_root();
    let cfg = match DeployConfig::read(Path::new(DEPLOY_CONFIG)) {
        Some(c) => c,
        None => { eprintln!("serve: {} not found", DEPLOY_CONFIG); std::process::exit(1); }
    };

    let listener = TcpListener::bind(format!("0.0.0.0:{}", port))
        .unwrap_or_else(|e| { eprintln!("serve: bind failed: {}", e); std::process::exit(1); });

    println!("hep-deploy webhook listener on :{}", port);
    println!("project: {} → {}", cfg.name, cfg.target);
    println!("POST /deploy to trigger\n");

    let cfg = Arc::new(cfg);
    let repo_root = Arc::new(repo_root);

    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                let cfg = Arc::clone(&cfg);
                let rr  = Arc::clone(&repo_root);
                thread::spawn(move || handle_webhook(s, cfg, rr));
            }
            Err(e) => eprintln!("accept error: {}", e),
        }
    }
}

// ════════════════════════════════════════════════════════════════════════════
// MAIN
// ════════════════════════════════════════════════════════════════════════════

fn usage() {
    println!(concat!(
        "hep-deploy — deploy manager for the hep ecosystem\n\n",
        "usage: hep-deploy <command> [options]\n\n",
        "commands:\n",
        "  init                    create .hep-deploy.json config\n",
        "  push [-v]               deploy current commit\n",
        "  rollback [n]            roll back n deploys (default: 1)\n",
        "  status                  show current deploy + last result\n",
        "  history                 full deploy log\n",
        "  logs [n]                show output from deploy #n (default: last)\n",
        "  list                    show config + releases on disk\n",
        "  serve [-p port]         webhook listener for CI integration\n\n",
        "config file: .hep-deploy.json\n\n",
        "deploy flow:\n",
        "  1. copies files to <target>/releases/<timestamp>/\n",
        "  2. runs steps in that directory\n",
        "  3. updates <target>/current symlink\n",
        "  4. prunes old releases beyond 'keep'\n\n",
        "ecosystem:\n",
        "  hep           version control  (92 commands)\n",
        "  hep-server    repo server       (port 7070)\n",
        "  hep-ci        CI runner         (port 7071)\n",
        "  hep-forge     code review       (port 7072)\n",
        "  hep-registry  packages          (port 7373)\n",
        "  hep-deploy    this              (port 7074)\n",
    ));
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() { usage(); return; }

    let rest = args[1..].to_vec();

    match args[0].as_str() {
        "init" => cmd_init(),

        "push" => {
            let verbose = rest.iter().any(|a| a == "-v");
            cmd_push(verbose);
        }

        "rollback" => {
            let steps: usize = rest.first()
                .and_then(|s| if s.starts_with('-') { None } else { s.parse().ok() })
                .unwrap_or(1);
            cmd_rollback(steps);
        }

        "status"  => cmd_status(),
        "history" => cmd_history(),

        "logs" => {
            let id = rest.first()
                .and_then(|s| if s.starts_with('-') { None } else { s.parse().ok() });
            cmd_logs(id);
        }

        "list" => cmd_list(),

        "serve" => {
            let mut port = DEPLOY_PORT;
            let mut i = 0;
            while i < rest.len() {
                if rest[i] == "-p" {
                    i += 1;
                    if i < rest.len() { port = rest[i].parse().unwrap_or(DEPLOY_PORT); }
                }
                i += 1;
            }
            cmd_serve(port);
        }

        "--help" | "-h" => usage(),
        "--version"     => println!("hep-deploy v1.0.0 (Rust edition)"),

        cmd => {
            eprintln!("hep-deploy: unknown command '{}'\nrun 'hep-deploy --help' for usage", cmd);
            std::process::exit(1);
        }
    }
}
