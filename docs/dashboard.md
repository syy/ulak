# The dashboard

`ulak ui` draws the server's Docker as a full-screen view in your terminal:
containers grouped by Compose project, their logs, inspect documents and live
CPU and memory, images, volumes, networks, and the stacks this machine keeps
running. It needs an interactive terminal; for something a script can read,
use `ulak status`.

The dashboard is in beta: its keys and layout may still change between
releases. Every action goes through the same command table and rules as
`ulak docker`, and destructive ones ask first. Tell us what is missing or
wrong at [github.com/syy/ulak/issues](https://github.com/syy/ulak/issues).

![ulak ui: containers grouped by Compose project with live CPU and memory](images/dashboard-containers.svg)

## Which server it shows

The same choice `ulak status` makes. Inside a Compose project, it is the
project's server, and that project is pinned to the top of the Containers tab
even when nothing runs yet. With several stacks declared there, it is the
server of a running one, and none is pinned. Inside an Ulak workspace without
a project, it is the workspace's server. Anywhere else, it is the global `host`, or else a
server this machine has declared stacks on. `@` switches to any server this
machine knows about.

The first connection is made before the screen is taken, so a passphrase or
host-key question can still be answered. Everything after that rides the same
shared SSH connection and never prompts: if the connection needs a question
answered again, the dashboard says the server is unreachable and keeps
retrying. Switching to a server with no open connection steps out of the
screen to connect, then comes back.

## Keys

Press `?` for the full list. The ones you need first:

| Key | Does |
|---|---|
| `tab` `←` `→` `1`–`5` | Switch tab: Containers, Images, Volumes, Networks, Ulak |
| `↑` `↓` `j` `k` | Move; `PgUp` `PgDn` `g` `G` jump |
| `⏎` | Logs of a container; fold a stack; inspect an image, volume or network |
| `l` | On a stack: every container's logs, merged by time |
| `e` | A shell inside the container (`bash` where the image has it, else `sh`) |
| `i` | Inspect a container: its ports, mounts and variables; `v` shows the raw `docker inspect` |
| `s` `r` `p` `K` | Stop or start, restart, pause or resume, kill |
| `d` `P` | Delete the selected item; prune the tab's unused ones — both ask first |
| `u` `D` `S` | `compose up -d`, `compose down` (asks first), sync now |
| `B` `p` | On a stack: `compose up -d --build`, `compose pull` |
| `L` | On the Ulak tab: the background service's log |
| `o` `y` | Open its forwarded `localhost` port in a browser, or list several; copy its id |
| `/` | Filter the list; in logs and inspect, search (`n` older, `N` newer) |
| `:` | Run any `ulak docker …` command and watch its output |
| `T` | Tasks: everything the dashboard ran, with its output; `x` stops one |
| `I` | Install, start or restart Ulak's background service when it has a problem (asks first) |
| `q` `esc` | Back, or quit |

A destructive action says what it will remove and starts on No:

![ulak ui: compose down asks first, with No selected](images/dashboard-confirm.svg)

`P` works on the whole tab, with or without a selection: on Images it
deletes every image no container uses, on Volumes the anonymous volumes no
container uses, on Networks the unused networks, and on Containers the
stopped containers. Named volumes are never pruned; `d` deletes one. On the
Images tab, `B` prunes the build cache Docker counts as reclaimable. The
question quotes `docker system df`'s own numbers, and a prune that worked
says how much Docker freed.

A stack's row shows as many of its forwarded ports as fit, then how many
more. `o` on a stack, or on a container with more than one port, lists them
all: `⏎` or `1`–`9` opens one in the browser and `y` copies
`localhost:<port>`. The list also says why a port would not answer:
something on this machine holds it, or no container is running for it.

In logs, `f` pauses and resumes following, `w` wraps long lines, `t` shows
Docker's timestamps and `c` clears the view. Scrolling up pauses by itself and
says how many newer lines are waiting. On a stack, `l` merges every
container's lines by time, each in its own colour:

![ulak ui: a stack's logs merged by time, searched for timeout](images/dashboard-logs.svg)

A container's `2 Inspect` pane opens on a summary: the ports it publishes
and where, what is mounted where (read-only ones say so), and the names of
the variables it was handed. Their values are hidden there, the rule the
audit trail keeps, since a summary is what ends up on a shared screen; `v`
swaps in the raw `docker inspect` document, values and all, and back.

`B` and `p` on a stack run `ulak docker compose up -d --build` and
`ulak docker compose pull` with its own Compose flags, as `u` runs `up -d`,
so they do what typing them would; the task list shows the build or the
pull. On the
Containers tab `P` stays the tab's prune; `p` is the stack's pull, as it is
an image's on the Images tab.

`L` on the Ulak tab shows the last 2,000 lines of the background service's
log, newest at the bottom: what each stack's sync moved and every warning
the service raised, such as a sync that failed or a stack it could not
keep up. The files a sync held as conflicts are in the stack's preview on
the same tab. `/` searches the log and `L` reads it again; `ulak service
logs -f` follows it in a terminal.

The header names the server's Docker version, CPUs, memory and the disk
Docker keeps its data on. When that disk has under 10 GiB free, or under a
tenth of its size, it reads `⚠ low disk` in red. A narrow window drops the
other facts first and then shortens the warning, rather than losing it; the
Ulak tab gives it a line of its own and adds that builds may fail.

A container's `3 Stats` pane charts its last two minutes of CPU and memory,
one sample a second:

![ulak ui: two minutes of a container's CPU and memory](images/dashboard-stats.svg)

The mouse works too. Click a tab or a row, and double-click a row to open
it; the wheel scrolls. Each key named in the bottom line is a button that
presses that key, so `d delete` asks the same question the key does. Dialog
buttons can be clicked, and a click outside a dialog closes it the way `esc`
would, which never confirms. Because the dashboard reads the mouse, selecting
text needs Shift-drag in most terminals, or Option-drag on a Mac. It asks the
terminal for clicks and the wheel only, never for movement, and reads what is
still on its way before it gives the terminal back, so nothing you click or
type in it ends up in your shell.

## What it runs

Everything the dashboard asks of the server is an ordinary Docker command over
your SSH connection, recorded in the same audit trail as the commands you type.

- One snapshot round reads the containers, and whatever the current tab shows,
  in a single connection. It runs every 15 seconds, and at once when
  `docker events` reports a change. `docker system df`, which sizes every
  layer and volume, runs only while the Images or Volumes tab is open.
- `docker events` and `docker stats` stream while it is open, and
  `docker logs -f` while a log view is. A stack's merged view follows all of
  its containers in one session: OpenSSH allows ten sessions on a connection
  by default (`MaxSessions`), and one per container used them up. Each
  stream runs under a small watchdog that ends the remote command when the
  dashboard's end of the connection closes, so nothing is left running on
  the server after you quit, even after a crash.
- Container, image, volume and network actions are the Docker commands of the
  same name, checked against the same routing table as `ulak docker`.
  Compose actions, `sync`, `doctor` and the `:` prompt run `ulak` itself with
  the project's exact Compose flags, so they synchronize, keep stacks live and
  forward ports exactly as the same command typed in a terminal would.
- When the dashboard reaches the server, on `ctrl-r`, and after an action
  that worked, it asks Ulak's background service to look at this server's
  live stacks now, instead of when its retry backoff next comes round. When
  no service is running, the bottom line says so on every tab and no stack
  shows forwarded ports: nothing is forwarding them.
- Whenever the service has a problem, `I`, or the button beside the
  warning, runs `ulak service install`, the fix the warning names, after
  asking. It installs and starts a missing service, starts a stopped one
  again and restarts one that runs an older build; the button and the
  question say which. A service you started by hand stays in charge, and
  the installed one takes over at your next login.

Quitting with `q` while tasks still run asks first. Running tasks are then
stopped the way Ctrl-C would stop them, and the dashboard stays up, saying
what it waits for, until they finish or four seconds pass; `q` or Ctrl-C
again leaves at once. Ctrl-C quits from anywhere without asking, and stops
running tasks the same way.
