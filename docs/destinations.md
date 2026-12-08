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

To use a different server for a running project, stop the original stack
explicitly before starting it on the new destination:

```bash
env ULAK_HOST=old-server ulak docker compose down
env ULAK_HOST=new-server ulak docker compose up -d
```

Repeat any Compose flags used to start the stack, such as `-f compose.dev.yaml`
or `-p my-app`. This starts the project on the new server. It does not migrate
Docker volumes or other server-owned data by itself.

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
