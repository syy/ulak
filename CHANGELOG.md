# Changelog

Notable changes to Ulak. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow
[SemVer](https://semver.org/spec/v2.0.0.html).

## 0.4.0

### Changed

- **Every local path Compose builds from or watches now travels.**
  Directories named in `build.additional_contexts` and every local
  `develop.watch` path are synchronized, so those builds and
  `docker compose watch` on the server see your files. Each build context is
  narrowed only by the `.dockerignore` at its own root: a nested context
  without one no longer loses what an outer context's `.dockerignore` drops.
- **Point the background service at the new version:** `ulak service
  install`. When the upgrade replaced the binary at the same path,
  `ulak service restart` is enough; Ulak says when the service runs another
  binary.
- `ulak ui` is no longer in beta.
- `ulak sync --dry-run` compares file contents on both machines, as a real
  sync does, and lists what it would pull and hold as well as what it would
  push and delete.
- A host written as a URI, such as `ssh://me@box:2222`, is refused, since
  ssh and rsync read it differently. The refusal gives the spelling that
  works and never repeats a password.
- `commands.jsonl`, the local audit log, rotates at 16 MiB and is readable
  only by you.

### Added

- **Server profiles.** `[profiles.<name>]` in any config file names a server
  and the settings that belong to it; `--server-profile <name>` or
  `ULAK_PROFILE` selects one.
- `--host <ssh-host>` before any command picks the server for that command.
  `ulak doctor --host <ssh-host>` checks a server outside any project, and
  read-only commands such as `ulak docker ps` work in any directory once a
  server is set.
- **More port forwarding** in `[forward]`: `remap` brings a server port home
  on another local port, `extra` forwards ports Compose does not report, and
  `reverse` forwards a port from the server to this machine, such as a
  debugger's. A foreground `ulak docker run -p …` gets a tunnel while it
  runs.
- **Settling conflicts.** `ulak sync --keep-local <path>` and
  `--keep-remote <path>` keep one copy. Files the background service holds
  as conflicts are listed by `ulak status`, shown in the dashboard's stack
  preview and named by `ulak docker compose` commands.
- `ulak volume copy <volume> --from <ssh-host> --to <ssh-host>` copies a
  named Docker volume to another server.
- `ulak clean --forget-destination <ssh-host> --all` retires what every
  checkout on this machine declared on a server, and `ulak clean --prune`
  retires stacks whose checkout or Compose file was deleted. Neither
  contacts a server.
- `ulak service status`, `ulak service logs [-n N] [-f]` and
  `ulak service restart`.
- `--json` on `ulak status`, `ulak doctor` and `ulak service status`.
- In the dashboard, `i` summarizes a container's ports, mounts and variable
  names (`v` shows the raw `docker inspect`), `B` and `p` on a stack run
  `compose up -d --build` and `compose pull`, `L` on the Ulak tab shows the
  service log, and the header warns when the disk Docker uses runs low.
- `buildx policy eval`, `buildx policy test` and `buildx history trace`, and
  their `builder` spellings, run on the server; the trace viewer comes home
  over a tunnel.

### Fixed

- On Linux, the background service no longer keeps itself busy by noticing
  its own reads of the project.
- Tunnels, probes and retries outside the shared SSH connection use the
  configured `ULAK_SSH_KEY`, `ULAK_SSH_KEY_FILE` and `ULAK_KNOWN_HOSTS`.
- A background service stopped by `SIGTERM` or `SIGINT` closes its tunnels
  and exits with 128+n, so launchd or systemd starts it again.
- An unknown host key and a changed one get different next steps.
- A deletion the server refuses, for example for a file's permissions or a
  read-only mount, is reported as such instead of blamed on the deletion
  limit; `ulak sync --dry-run` lists those files.
- `ulak doctor` counts a server's memory as the smaller of the machine's and
  its cgroup limit.
- With systemd, `ulak service install --no-start` no longer promises a start
  at the next login.
- With no service running, a script is pointed to
  `ulak service run --foreground` instead of to an install.

## 0.3.1

No changes to Ulak. 0.3.0 never reached the crates.io index, so
`cargo install ulak` still installed 0.2.0; this release brings 0.3.0's
changes there.

## 0.3.0

### Changed

- **Remote commands run as channels of one SSH connection.** A helper Ulak
  starts on the server, without installing anything, runs each command, so
  parallel commands no longer hit sshd's `MaxSessions` limit, and a command
  whose caller is stopped stops on the server too. A command killed by a
  signal exits with 128+n instead of 255. After `usermod -aG docker`, the
  next command logs in again and has the group. Servers without `python3` or
  unix-socket forwarding keep using SSH sessions; `ulak doctor` shows which
  is in use.
- **`P` on the dashboard's Images tab deletes every image no container
  uses**, not only dangling ones. It quotes `docker system df` first and says
  how much Docker freed.

### Added

- `I` in the dashboard installs, starts or restarts the background service
  when it has a problem, after asking.
- `B` on the Images tab prunes the build cache.
- A stack's row shows the forwarded ports that fit; `o` lists them all and
  says why a port would not answer.

### Fixed

- `P` on the Volumes tab never removes a named volume; before Docker 23 it
  now prunes nothing.
- Clicks and keys made in the dashboard no longer end up in the shell.
- A stack's merged logs use one SSH session instead of one per container.
- The dashboard wakes the background service when it reaches the server.
  Ports no service forwards are no longer shown, and every tab says when no
  service is running.
- `?` and `q` stay on a footer too narrow for every key.

## 0.2.0

The first four changes below can change what an existing project sends or
requires; read them before upgrading.

### Changed

- **The server needs Python 3.7 or later.** Ulak sends its helpers over SSH
  without installing anything. A command that synchronizes stops before
  sending anything if the server lacks `python3`; `ulak doctor` reports it.
- **A file edited on both ends is held as a conflict instead of last write
  winning.** Sync compares both copies with the content the two ends last
  agreed on. A file changed on both is kept on both and named in a warning,
  and a file deleted here is not deleted there if the server changed it.
  Before there is agreed content, `[sync] no_history` decides: `send` (the
  default) sends this machine's copy and names each file it sent; `hold`
  keeps both. `ULAK_SYNC_NO_HISTORY` sets it too.
- **`.gitignore` is no longer read**, because Docker does not read it either.
  Mounted directories sync whole except `.git`, `.DS_Store` and Ulak's
  temporary files; build contexts are still filtered by `.dockerignore`. Use
  `[sync] exclude` to keep paths local; `[sync] include` overrides both.
- **`[sync]` paths are relative to the Compose project directory**, not to
  the workspace anchor; `../` reaches a sibling. Projects whose anchor is the
  project directory are unaffected.
- Saves, deletions and small server output travel over one persistent SSH
  channel; large files and new directories still use rsync. A full sync
  compares both ends by directory digests and hands rsync only what differs.
  On Linux servers with Python 3.9 or later, files the stack writes come back
  shortly after they change.
- Pulled files land through directories held open from the project root, so
  a directory swapped for a symlink cannot redirect them.
- The background service picks up `[sync]` changes without a restart.

### Added

- `ulak ui` (beta): a full-screen terminal dashboard for the server's Docker.
  It shows containers grouped by Compose project with live CPU and memory,
  merged stack logs with search, inspect, stats, images, volumes, networks
  and this machine's live stacks. Keys and layout may still change; see
  `docs/dashboard.md`.
- `ulak status`, `sync`, `doctor` and `clean` take a stack's Compose project
  name and work from any directory; `ulak status` alone shows every stack
  declared in the checkout. Write `name@server` when two servers have a stack
  of that name; see `docs/stacks.md`.
- `--raw` on those four commands prints suggested commands in full instead of
  by stack name.

### Fixed

- A file saved during a sync no longer becomes a permanent conflict: it is
  sent as it is then, or, if it changes while being read, waits for the next
  sync.
- A directory a pull brings home keeps the server's mode, so later pushes no
  longer fail on directories the SSH user does not own.
- A profile that stays inside the project keeps the wider layout the
  workspace already uses, instead of asking to run again on every run.
- After a reinstall, the service warns that it is still running the build it
  started from.

## 0.1.0

First public release. macOS and Linux.

- `ulak docker <command>` runs a supported Docker or Compose command on a
  server over SSH after rsync has placed the files it needs. No local daemon,
  no agent on the server.
- The Compose model, resolved on the server, decides which local paths travel:
  bind mounts, `env_file`, `configs`, build contexts, and siblings such as
  `../shared`.
- Commands are routed by a table; one the table lacks is refused by name.
  `docs/docker-commands.md` is generated from it.
- rsync never runs with `--delete`. A remote file is deleted only if Ulak
  recorded sending it and it is gone locally. More than 25 deletions ask first.
  `[sync] protect` paths never travel.
- Files written by containers come back to the local checkout. Last write
  wins.
- Published ports are forwarded to `localhost` over SSH tunnels.
- A user-level background service (launchd or systemd) keeps sync and tunnels
  alive for running stacks. It installs only from an interactive terminal;
  `[service] auto = false` turns it off.
- `ulak shim` puts a stand-in `docker` on `PATH` so project scripts reach the
  server unchanged.
- `ulak doctor` checks local tools, the server, and every path in the Compose
  model.
- A running stack keeps its declared server after a `host` edit;
  `ulak clean --forget-destination` retires a declaration for a dead server
  without contacting it.
- Configuration in three TOML layers, `ULAK_*` variables, and flags;
  `ulak config` shows the effective value and its source.
- `ulak init`, `ulak sync --dry-run`, `ulak status`, `ulak completions`.
- Prebuilt binaries for macOS (arm64, x86_64) and Linux (x86_64, aarch64),
  and a Homebrew tap: `brew install syy/tap/ulak`.
