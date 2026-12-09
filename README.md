# Ulak

[![CI](https://github.com/syy/ulak/actions/workflows/ci.yml/badge.svg)](https://github.com/syy/ulak/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/ulak.svg)](https://crates.io/crates/ulak)
[![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

Run the Docker workloads for a local project on a server you control.

![A Mac with no Docker runs ulak docker compose up -d on demo-server, opens the app on localhost:8525, edits a page that goes live on the server, then opens ulak ui](https://raw.githubusercontent.com/syy/ulak/main/docs/images/demo.gif)

Ulak keeps your editor and source checkout on your computer. It synchronizes
the files that Docker needs, runs Docker commands over SSH, and forwards
published ports back to `localhost`. Builds and containers use the CPU, memory,
disk, and architecture of the server.

You do not need a local Docker daemon or Docker Desktop. Ulak itself installs
nothing on the server and opens no network port there.

```text
local checkout  ⇄  sync over SSH   ⇄  remote workspace
                                             │
                                             └── Docker / Compose
localhost       ◀──── SSH tunnels ───────────┘
```

Ulak supports macOS and Linux.

## Quick start

After you [install Ulak](#install), open a project that has a Compose file:

```bash
cd ~/projects/my-app
ulak init my-server
ulak doctor
ulak docker compose up -d
```

`my-server` can be an SSH alias, a hostname, or `user@hostname`. An
`ssh://` URI is refused; for a server on another port, give it a `Host`
entry with `Port` in `~/.ssh/config` and use that alias.

By default, the first ordinary command in a terminal also installs a local
background service for live sync and port forwarding. See
[Background service](#background-service) to configure or disable it.

- `init` creates `ulak.toml`. It is optional; you can write the file yourself.
- `doctor` checks your computer, the server, and the paths in the Compose model.
- `up -d` synchronizes the project and starts the stack on the server.

Once the stack is running, Ulak keeps the remote workspace in sync. Files made
by a container, such as generated code or migrations, come back to your local
checkout. Published ports are available on `localhost`.

Use the Docker commands you already know:

```bash
ulak status
ulak docker compose logs -f
ulak docker compose exec app sh
ulak docker compose down
```

## Install

### On your computer

You need macOS or Linux, OpenSSH and rsync 3.2 or later. Apple's built-in
openrsync is not supported; install `rsync` with Homebrew on macOS.

Install a prebuilt release:

```bash
curl --proto '=https' --tlsv1.2 -LsSf \
  https://github.com/syy/ulak/releases/latest/download/ulak-installer.sh | sh
```

Or use Homebrew (also installs rsync) or Cargo (requires Rust 1.89 or later):

```bash
brew install syy/tap/ulak
# Or build from source:
cargo install ulak
```

### On the server

The server needs key-based SSH access, Docker Engine, rsync 3.2 or later,
and Python 3.7 or later. Compose projects also need Docker Compose v2.
The SSH user must be able to run Docker without `sudo`.

Run `ulak doctor` to check the requirements and get commands to fix missing
tools. To check a server before any project points at it, run doctor with
`--host` outside a project:

```bash
ulak doctor --host my-server          # add --json for scripts
```

It checks SSH, the Docker daemon without `sudo`, Docker Compose v2, rsync,
Python 3 and free disk space. Without Ulak installed, a cloned repository's
script checks the same requirements, plus memory, firewall and exposed ports:

```bash
ssh my-server 'bash -s' < scripts/check-server.sh
```

Ulak sends Python helpers over SSH without installing them. Linux servers
with Python 3.9 or later support prompt detection of server-side file changes;
other supported servers use periodic comparisons.

Commands share one SSH connection per server. Each one runs as a channel of
that connection through a helper that Ulak starts on the server for it, so
parallel commands do not run into sshd's `MaxSessions` limit, and a command
whose caller is stopped stops on the server too. Commands get the environment,
groups and forwarded agent of that connection's login. A new helper takes over
every ten minutes, and as soon as the account gains a group, so other changes
to the login environment reach commands within ten minutes. If the server does
not allow unix-socket forwarding (`AllowStreamLocalForwarding`), commands use
ordinary SSH sessions instead; `ulak doctor` shows which one is in use.

## Why not `DOCKER_HOST=ssh://`?

An SSH Docker context moves the Docker API connection, but bind mounts still
refer to the server's filesystem. Ulak first synchronizes the required files,
then runs Compose in the remote workspace. Relative bind mounts, `env_file`,
`configs`, build contexts and sibling paths such as `../shared` keep their meaning.

## How synchronization works

Ulak asks the server's `docker compose config` which local paths the project
needs. It copies those paths, including sibling directories, rather than an
entire repository by default.

Local edits go to the server; files created or changed by containers come back.
If both sides changed a file differently since their last agreed content, Ulak
keeps both copies and reports a conflict; `ulak status` lists the files the
background service holds. It does not merge files: choose a copy with
`ulak sync --keep-local <path>` or `ulak sync --keep-remote <path>`, or make
both copies agree yourself.

**Without recorded common content, `[sync] no_history = "send"` is the default:
the local copy replaces a differing server copy, with a warning.** Set it to
`"hold"` to keep both copies instead. See the
[synchronization guide](https://github.com/syy/ulak/blob/main/docs/synchronization.md)
for conflict resolution, deletion rules and transfer limits.

## Docker commands

Put `ulak` before a supported Docker command:

```bash
ulak docker build -t api .
ulak docker run --rm image
ulak docker cp app:/tmp/out.txt .
ulak docker compose -f compose.yaml -f compose.dev.yaml -p my-app up -d
```

Run `ulak docker --help` or see the
[Docker command map](https://github.com/syy/ulak/blob/main/docs/docker-commands.md).
Commands that Ulak cannot route safely are refused.

Commands that only read the server, such as `ps`, `images`, `logs`, `inspect`
and `version`, need only a server: with `--host`, `ULAK_HOST`, a server profile
or a host in the global config they work in any directory. Everything that
changes the server or synchronizes files (`rm`, `stop`, `exec`, `build`, `run`
and the rest) needs a local workspace: a directory with `ulak.toml` or
`ulak.local.toml` in or above it, which
`ulak init` creates.

### Project scripts that call `docker`

Run an existing script through a temporary shim:

```bash
ulak shim run -- ./scripts/start.sh
```

For a persistent shim, use `ulak shim install`, `ulak shim status` and
`ulak shim uninstall`. Installation asks before changing a shell profile;
uninstall removes only Ulak's block.

## Dashboard

`ulak ui` opens a full-screen view of the server's Docker in your terminal:
containers by Compose project with live CPU and memory, logs, stats, images,
volumes and networks, with start, stop, restart and delete one key away.

```bash
cd ~/projects/my-app
ulak ui
```

![ulak ui: containers grouped by Compose project with live CPU and memory](https://raw.githubusercontent.com/syy/ulak/main/docs/images/dashboard-containers.svg)

Destructive actions ask first, with No as the default. See the
[dashboard guide](https://github.com/syy/ulak/blob/main/docs/dashboard.md)
for every key and what it runs on the server.

## Main commands

| Command | Purpose |
|---|---|
| `ulak init [host]` | Create an optional project configuration. |
| `ulak doctor [stack]` | Check local tools, the server, and Compose references; with `--host` outside a project, check that server alone. |
| `ulak docker <command>` | Run a supported Docker command on the server. |
| `ulak sync [stack]` | Synchronize the current project once. |
| `ulak status [stack]` | Show the workspace, stack, service, and forwarded ports. |
| `ulak ui` | Open the dashboard: containers, logs, images, volumes and networks. |
| `ulak config` | Show the effective settings and the layer that supplied each one. |
| `ulak shim ...` | Let project scripts use the remote Docker daemon. |
| `ulak clean [stack]` | Remove the selected remote workspace when no stack uses it. |
| `ulak clean --forget-destination <ssh-host>` | Retire what this checkout declared on a server that no longer exists, without contacting it. Add `--all` for every checkout on this machine. |
| `ulak clean --prune` | Retire stacks whose checkout or Compose file was deleted, such as a removed worktree, without contacting any server. |
| `ulak volume copy <volume> --from <ssh-host> --to <ssh-host>` | Copy a named Docker volume to another server, for moving a stack. |
| `ulak service ...` | Install, restart, remove, run, inspect, or read the log of the local background service. |
| `ulak completions <shell>` | Generate Bash, Zsh, or Fish completions. |

`[stack]` is a Compose project name; see [several stacks in one checkout](https://github.com/syy/ulak/blob/main/docs/stacks.md).

`--host <ssh-host>` before any command picks the server for that one command,
over `ULAK_HOST` and every config file: `ulak --host staging docker ps`.
`doctor` and `init` also take it after the command. A stack already declared
on another server keeps its server, and the command is refused rather than
sent to either one.

`--server-profile <name>` (or `ULAK_PROFILE`) selects a named
`[profiles.<name>]` server from any config file:
`ulak --server-profile gpu docker compose up -d`. Each `ULAK_*` variable
still wins over the profile's matching setting, but a profile is never
carried to a server other than the one it names: with `--host` or
`ULAK_HOST` aimed elsewhere, a typed profile is refused and an exported
one is ignored. It is not Compose's
`--profile`, which keeps its meaning. See
[server profiles](https://github.com/syy/ulak/blob/main/docs/env.md#server-profiles).

For scripts and agents, `ulak status --json`, `ulak doctor --json` and
`ulak service status --json` print one JSON object on stdout with sorted keys
and no color. `doctor --json` keeps doctor's exit code. See
[machine-readable output](https://github.com/syy/ulak/blob/main/docs/env.md#machine-readable-output).

`ulak sync --dry-run` previews uploads, downloads, remote deletions and held
conflicts without changing synchronized files or sync state. It still contacts
the server to compare contents.
See [preview details](https://github.com/syy/ulak/blob/main/docs/synchronization.md#previewing-a-sync).

When you change `host`, Ulak's management commands can keep addressing the
server recorded for a running stack. See
[Changing a stack's server](https://github.com/syy/ulak/blob/main/docs/destinations.md) for destination selection,
copying named volumes with `ulak volume copy`, and retiring a server that no
longer exists. For throwaway cloud servers, see
[Ephemeral and cloud dev boxes](https://github.com/syy/ulak/blob/main/docs/destinations.md#ephemeral-and-cloud-dev-boxes).

## Configuration

Settings apply in this order; later layers override earlier ones:

1. Global: `~/.config/ulak/config.toml`
2. Project: `ulak.toml`
3. Checkout: `ulak.local.toml`
4. The selected [server profile](https://github.com/syy/ulak/blob/main/docs/env.md#server-profiles), if any
5. Environment variables (`ULAK_HOST` for `host`)
6. CLI flags (`--host` for `host`)

So `host` comes from `--host`, else `ULAK_HOST`, else the selected profile,
else `ulak.local.toml`, else `ulak.toml`, else the global config;
`ulak config` names the winner.

Project and checkout files sit next to the Compose file. Lists and the
`[forward] remap` table replace earlier ones rather than merging. Run
`ulak config` to inspect the result, or `ulak config --json` for scripts.
The first ordinary interactive run creates a fully commented global config.
The old `.config/ulak.toml` project location is ignored.

```toml
host = "my-server"

[sync]
exclude = ["node_modules", ".venv", "target"]
protect = ["data/", "uploads/"]
max_delete = 25
```

Paths in `[sync]` are relative to the Compose project directory, even when
the stack mounts something outside it; use `../web/uploads/` for a sibling
folder. A pattern without a slash, such as `node_modules`, matches at any
depth in every folder that travels.

`[sync] include` sends paths an exclude or a `.dockerignore` would drop. It
defaults to `.env`; setting it replaces that default. To keep `.env` local,
exclude it and leave it out of `include`.

### Protect server-owned data

`[sync] protect` paths are never uploaded, downloaded or deleted. Use it for
database files and uploads, not source code or generated files you want back.
`ulak doctor` suggests writable mounts that may need protection.

See [Environment variables](https://github.com/syy/ulak/blob/main/docs/env.md)
for all settings, SSH keys and agent setup.

## Background service

The first ordinary interactive command installs a local user service using
launchd on macOS or systemd on Linux. For stacks left running, it synchronizes
files, maintains localhost ports and reconnects after interruptions. Nothing
is installed automatically in non-interactive runs or on the server.

To disable automatic installation, set this in the **global** configuration:

```toml
[service]
auto = false
```

| Command | Purpose |
|---|---|
| `ulak service run --foreground` | Run continuous sync and tunnels manually. |
| `ulak service install` | Install or refresh the service; run after moving the binary. |
| `ulak service restart` | Restart the installed service, e.g. after upgrading in place. |
| `ulak service status [--json]` | Show whether the service is installed and running, its pid, log, stacks, and what to run when it is not. |
| `ulak service logs [-n N] [-f]` | Print the last N lines (default 50) of the service log; `-f` follows it. |
| `ulak service uninstall` | Stop and remove the installed service. |

`run --foreground` stops on Ctrl-C, SIGINT or SIGTERM and closes its tunnels
before it exits.

`restart` installs nothing: without an installed service, or with
`auto = false`, it says which command to run instead. It runs the binary the
installed service names and says so when that is not the `ulak` you typed;
`ulak service install` points it at the current one.

Keep `auto = false` to prevent a later terminal command from reinstalling it.
Small changes use a persistent SSH connection; larger transfers use rsync.
See the [synchronization guide](https://github.com/syy/ulak/blob/main/docs/synchronization.md)
for server-change detection and full comparisons.

## Ports and access

Publish ports on server loopback:

```yaml
services:
  web:
    ports:
      - "127.0.0.1:8080:80"
```

With the stack and background service running, this is available at
`http://localhost:8080`. A busy local port is reported; other ports still open.

To bring a server port home on a different local port, for example when a
local Postgres already holds 5432, remap it in `ulak.toml`, `ulak.local.toml`
or the global config:

```toml
[forward]
remap = { "5432" = 15432, "3000" = 13000 }
```

Keys are the server's published ports; values are local ports on
`127.0.0.1`. Ports must be 1–65535, and two server ports cannot share a local
port. A later layer replaces the whole map, and `remap = {}` clears it. The
running service picks up an edit and reopens the tunnels; `ulak status` then
shows `localhost:15432 → db:5432`. A remap never takes a local port from a
service that publishes that number itself: that service keeps it, and the
conflict is reported.

Compose never reports the ports of a `network_mode: host` service, a
sidecar's admin UI or a port a process opens at runtime. Name them in
`[forward] extra` to bring them home anyway:

```toml
[forward]
extra = ["8080", "18080:9000"]
```

Each entry is `PORT` (the same number on both ends) or `LOCAL:SERVER`; the
tunnel reaches the server's `127.0.0.1`. A bare `PORT` follows `remap`, a
spelled `LOCAL:SERVER` keeps its local port. `ulak status` shows
`localhost:18080 → server:9000`, and `o` in `ulak ui` offers it like any other
port. An extra never takes a local port from a published service, and one
that repeats a published port is the same tunnel.

`[forward] reverse` runs the other way, from the server to this computer
(`ssh -R`), for a webhook receiver, a debugger such as Xdebug or Delve, or a
model served locally:

```toml
[forward]
reverse = ["9003", "18000:8000"]
```

Each entry is `PORT` or `SERVER:LOCAL` — in both lists the first number is the
end that listens. Ulak asks the server to listen on its `127.0.0.1` only, never
on a public interface; an sshd configured with `GatewayPorts yes` overrides
that request and listens on every interface, so check
`sshd -T | grep -i gatewayports` on a shared server. The listener is reachable
from processes on the server and from `network_mode: host` containers. A
container on a bridge network that resolves `host.docker.internal` reaches the
bridge gateway, not the server's loopback, so it cannot use a reverse tunnel.
`ulak status` shows `server:18000 → localhost:8000`; a port the server refuses
(something there already listens) is reported and retried about once a minute. A
reverse port the stack publishes itself is refused with the reason, and so is
a reverse entry that would hand an `extra` entry's server port straight back to
its local port, which is a loop.

Both are lists: a later layer replaces the whole list, and `[]` clears it. The
running service picks up an edit, and `forward.auto = false` turns them off
with everything else. `ULAK_FORWARD_EXTRA` and `ULAK_FORWARD_REVERSE` take
the same entries, one per line.

A foreground `ulak docker run -p 8080:80 nginx` opens the same kind of tunnel
for as long as the container holds the terminal: Ulak prints
`forwarding localhost:8080 → 127.0.0.1:8080 …` on stderr and closes it when
the container exits. `-p`/`--publish` forms with a fixed host port are
tunnelled, including `127.0.0.1:8080:80`, `8080:80/tcp` and equal-length
ranges such as `8080-8082:80-82`; `[forward] remap` moves the local end and
`[forward] auto = false` turns these tunnels off. Ulak names, and does not
tunnel, UDP/SCTP ports, ports the server picks (`-p 80`, `-p 127.0.0.1::80`,
`-P`) and a local port it cannot bind; the container still runs. A detached
`ulak docker run -d -p …` keeps stdout to the container id and leaves its
ports on the server: use `ulak docker compose` for tunnels the background
service maintains, or `ssh -L`.

**`"8080:80"` publishes on all server interfaces.** A localhost tunnel does not
make that server port private, and Docker's port rules can bypass UFW.
`ulak doctor` warns about public bindings.

Forwarding is TCP-only. UDP is unsupported, and `network_mode: host` ports
are forwarded only when listed in `[forward] extra`. Containers reach services
on your computer only through `[forward] reverse`, with the limits above.

## Data safety

- Ulak never uses `rsync --delete` and never deletes local files during a pull.
- Remote deletion requires a tracked file that is absent locally. A server
  edit since the last agreed content is kept and brought back instead.
- With no agreed content, a recorded send can authorize deletion even if the
  server changed the file. Sends known never to have arrived are excepted;
  see [deletion rules](https://github.com/syy/ulak/blob/main/docs/synchronization.md#deletion-safety).
- Protected paths and unclaimed server-created files are not deleted.
- More than 25 remote deletions require confirmation by default; configure
  `sync.max_delete` or `--max-delete` to change the limit.

Workspaces are isolated per client and checkout, locked during changes, and
checked for identity conflicts. SSH host-key checking stays enabled.

## Known limits

- Absolute and `~` paths in Compose refer to the server; `ulak doctor` checks them.
- Conflicts require a choice: Ulak does not merge or create conflict files.
- Rsync compares files before writing them: a concurrent server edit can be
  overwritten. Avoid editing locally a file that a container is rewriting.
- Digest caching assumes consistent filesystem clocks. Network filesystems
  with clock skew can hide a change.

See [Synchronization](https://github.com/syy/ulak/blob/main/docs/synchronization.md)
for resolving conflicts, finding warnings and clearing digest caches.

## Using Ulak from an agent

Set `ULAK_HOST` and provide SSH credentials through environment variables.
Keep a stable workspace namespace and UUID; persist the state directory for
deletion tracking and common-content history. Without history, the default
`sync.no_history = "send"` can replace a differing server copy.

Follow the [agent setup](https://github.com/syy/ulak/blob/main/docs/env.md#using-ulak-from-an-agent)
for identities, credentials and host-key verification. For Claude Code, Codex
and other sandboxed runners, see
[AI coding agents](https://github.com/syy/ulak/blob/main/docs/env.md#ai-coding-agents-claude-code-codex-sandboxed-runners):
it covers headless SSH, JSON reports, conflicts without a terminal, and
`ulak shim run` for scripts that call `docker`.

## Demo

From a cloned repository:

```bash
cd examples/demo
ulak init my-server
ulak doctor
ulak docker compose up -d --build
ulak docker compose logs prober
# Open http://localhost:8080
ulak docker compose down
ulak clean
```

## Contributing

See [`CONTRIBUTING.md`](https://github.com/syy/ulak/blob/main/CONTRIBUTING.md) for the checks and commit format,
[`AGENTS.md`](https://github.com/syy/ulak/blob/main/AGENTS.md) for the design guide, and [`SECURITY.md`](https://github.com/syy/ulak/blob/main/SECURITY.md)
to report a vulnerability privately. Releases are listed in
[`CHANGELOG.md`](https://github.com/syy/ulak/blob/main/CHANGELOG.md).

## License

Licensed under either [Apache-2.0](https://github.com/syy/ulak/blob/main/LICENSE-APACHE) or [MIT](https://github.com/syy/ulak/blob/main/LICENSE-MIT), at
your option.
