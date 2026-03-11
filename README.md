# hep-deploy (Rust edition) — build guide

## requirements

- Rust 1.70+ and Cargo
- `rsync` on PATH (preferred for file copy) or `tar` as fallback
- No system zlib needed — uses flate2 crate for reading hep commit objects

## build

```sh
cd hep-deploy-rust
cargo build --release
```

binary: `target/release/hep-deploy`

## quickstart

```sh
# in your hep repo:
hep-deploy init          # creates .hep-deploy.json
# edit .hep-deploy.json: set target, steps, type
hep-deploy push          # deploy current commit
hep-deploy status        # check what's running
hep-deploy rollback      # undo last deploy
```

## commands

| command | description |
|---|---|
| `init` | create `.hep-deploy.json` config in current directory |
| `push [-v]` | copy files + run steps + update symlink |
| `rollback [n]` | repoint `current` symlink to n deploys back (default: 1) |
| `status` | show current release + last deploy result |
| `history` | full table of all deploys |
| `logs [n]` | print step output from deploy #n (default: last) |
| `list` | show config + releases on disk |
| `serve [-p port]` | webhook listener — `POST /deploy` triggers a push |

## config file (.hep-deploy.json)

```json
{
  "name": "myapp",
  "target": "/srv/myapp",
  "type": "script",
  "keep": 5,
  "pre_deploy": "echo starting",
  "post_deploy": "systemctl reload nginx",
  "steps": [
    "make",
    "make install"
  ]
}
```

### type values

| type | meaning |
|---|---|
| `script` | run steps, done |
| `systemd` | run steps, then restart service |
| `web` | run steps, reload nginx/apache |
| `static` | copy files to target, done |

## deploy flow

```
1. read .hep-deploy.json
2. read HEAD commit from .hep/
3. copy repo files → <target>/releases/<timestamp>/
4. run pre_deploy (if set)
5. run steps in release dir, log to .hep-deploy/logs/<id>.log
6. run post_deploy (if set)
7. atomic symlink: <target>/current → new release dir
8. prune old releases beyond 'keep'
```

## storage layout

```
.hep-deploy/
  id_counter          monotonic deploy ID
  deploys.log         pipe-separated history records
  logs/
    1.log             step output from deploy #1
    2.log             step output from deploy #2

<target>/
  releases/
    1700000000-000000000/   full copy of repo at deploy time
    1700000001-000000000/
  current -> releases/1700000001-000000000   (symlink)
```

## webhook integration

```sh
# start listener
hep-deploy serve -p 7074

# trigger from hep-ci or curl
curl -X POST http://localhost:7074/deploy
# → {"status":"ok"}
```

## dependencies

| crate | purpose |
|---|---|
| `flate2` | decompress hep commit objects (zlib) to read author/message |
| `chrono` | timestamp formatting in history/status output |

## ecosystem

```
hep           version control    (92 commands)
hep-server    git repo server    (port 7070)
hep-ci        CI runner          (port 7071)
hep-forge     code review        (port 7072)
hep-registry  package registry   (port 7373)
hep-deploy    this               (port 7074)
```
