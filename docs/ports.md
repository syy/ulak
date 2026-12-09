# Ports and access

For the basics, see the [README](../README.md#ports-and-access). This guide
covers remapping, extra and reverse tunnels, and `docker run -p`.

## Published ports

Publish ports on server loopback:

```yaml
services:
  web:
    ports:
      - "127.0.0.1:8080:80"
```

With the stack and background service running, this is available at
`http://localhost:8080`. A busy local port is reported; other ports still open.

## A different local port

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

## Ports Compose does not report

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

## From the server to your computer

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

## `docker run -p`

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

## Limits

**`"8080:80"` publishes on all server interfaces.** A localhost tunnel does not
make that server port private, and Docker's port rules can bypass UFW.
`ulak doctor` warns about public bindings.

Forwarding is TCP-only. UDP is unsupported, and `network_mode: host` ports
are forwarded only when listed in `[forward] extra`. Containers reach services
on your computer only through `[forward] reverse`, with the limits above.
