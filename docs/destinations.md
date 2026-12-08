# Changing a stack's server

A stack declaration records the server it was brought up on, and that
declaration outranks a later `host` edit for Ulak's own commands typed without
`-f` or `-p` (`doctor`, `status`, `sync`, `clean`) or with a stack name:
otherwise a config change would move a running stack's background job to a
different daemon. When the two disagree, those commands say so and keep
addressing the declared server. The commands they print reach it too: Ulak's
by the stack's name, Docker's with `env ULAK_HOST=<declared>`. `ulak docker ...`
and any command given explicit `-f`/`-p` follow the configuration as usual.

If the declared server no longer exists,
`ulak clean --forget-destination <ssh-host>` retires the declaration from this
machine. It never contacts the server and deletes nothing on it. The checkout
keeps its record of what it sent there, so `env ULAK_HOST=<ssh-host> ulak clean`
can still remove those files properly if the host ever answers again.

`--all` does the same for every checkout on this machine, and `--prune`
retires stacks whose checkout is gone; see
[Ephemeral and cloud dev boxes](#ephemeral-and-cloud-dev-boxes).

To use a different server for a running project, stop the original stack
explicitly before starting it on the new destination:

```bash
env ULAK_HOST=old-server ulak docker compose down
env ULAK_HOST=new-server ulak docker compose up -d
```

Repeat any Compose flags used to start the stack, such as `-f compose.dev.yaml`
or `-p my-app`. This starts the project on the new server. It does not migrate
Docker volumes or other server-owned data by itself.

## Ephemeral and cloud dev boxes

A dev box you create and destroy, such as a cloud VM, a spot GPU instance or a
machine on your tailnet, works like any other server. When it is destroyed,
this machine still has the stacks declared on it, and the background service
keeps trying to reach it. Two commands remove those declarations without
contacting any server:

```bash
ulak doctor --host gpu-box                     # check the new box
ulak --host gpu-box docker compose up -d       # or: ulak --server-profile gpu ...
# ... work, then destroy the box ...
ulak clean --forget-destination gpu-box --all --yes
ulak clean --prune
```

`ulak clean --forget-destination <ssh-host> --all` retires every stack declared
on that server, from every checkout on this machine, including projects you
are not in and worktrees you have deleted. Run it from any directory. Name the
server as `ulak status` lists it; for a stack started with
`--server-profile`, that is the profile's host. Stacks on other servers stay.
If nothing is declared on that server, the command fails and lists the servers
that are, so a teardown script that runs it twice exits non-zero the second
time. Only the listed stacks are retired: one declared while the question
waits stays, and the output says so.

`ulak clean --prune` retires the stacks whose directory or listed Compose file
no longer exists on this machine, on any server. A checkout that exists but
cannot be read, or whose configuration does not parse, is kept. Two checkouts
that still exist look deleted: one on a disk that is not mounted, and one
switched to a branch that lacks a Compose file the stack was started with,
such as `-f compose.dev.yaml`. Check the list before you agree, and before
passing `--yes` from a script or hook.
A stack that was still up keeps running on its server. The output gives the
command that stops it.

Both commands list what they will retire and ask first. Without a terminal
they refuse unless you pass `--yes`. Neither takes `--host`,
`--server-profile` or Compose flags, since they choose stacks by the server
they name or by a missing checkout. Neither deletes anything on a server, and
both keep this machine's sync records. The background service reads the
declarations every five seconds and then closes the retired stacks' tunnels.

## Copying named volumes

`ulak volume copy` copies one named Docker volume from one server to another.
Run it after `down` and before `up`, once for each volume the stack keeps:

```bash
env ULAK_HOST=old-server ulak docker compose down
ulak volume copy my-app_db --from old-server --to new-server
env ULAK_HOST=new-server ulak docker compose up -d
```

The volume is named by its Docker name. Compose names volume `db` of project
`my-app` as `my-app_db`; `env ULAK_HOST=old-server ulak docker volume ls` lists
them. `--to-name <name>` gives the copy another name, which also allows a copy
on the same server. `--from` and `--to` are SSH destinations, like `host`.
The command does not use the project's configuration and does not need to run
in a project directory.

How the copy works:

- A throwaway helper container on each server runs `tar`, and the archive
  travels through this machine over SSH. The helper image (`busybox` unless
  `--image` names another) must already be on both servers: Ulak never pulls
  it. A missing image stops the copy before anything moves and prints the
  `docker pull` to run.
- A destination that does not exist is created with the source volume's
  labels. For a Compose volume copied under its own name, this lets
  `docker compose up` on the new server use it without warning that it was
  not created by Compose. With `--to-name`, the labels still name the source's
  project and volume.
- The archive lands in a hidden directory inside the destination volume and
  moves into place only when both ends succeed. A failed or interrupted copy
  leaves an existing destination's contents as they were, and removes a
  destination volume it created.
- File contents, modes, numeric owners (including the volume root's),
  symlinks, hard links and file modification times are kept. Extended
  attributes, ACLs and directory modification times are not.

Some situations need consent. A terminal asks, with No as the default.
`--force` gives consent in scripts. Without a terminal or `--force`, the copy
is refused:

- **The destination volume is not empty.** With consent its contents are
  *replaced* by the copy, never merged with it.
- **A running container uses the destination volume.**
- **A running container uses the source volume.** A database copied while it
  writes may be inconsistent; stop the stack first.

A copy onto the same volume is always refused, including when `--from` and
`--to` are two names for one server: Ulak compares the Docker daemons' IDs.
When either server does not report its ID, a copy that keeps the volume's name
is refused too; `--to-name` still works.
