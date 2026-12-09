# Synchronization

For installation and everyday commands, see the [README](../README.md).
This guide covers conflicts, deletion decisions and transfer limitations.
Contributors: the reasoning behind these rules is in the
[sync design notes](sync-design.md).

## Selection and transfer

For Compose projects, Ulak synchronizes the paths referenced by the server's
resolved Compose model, including sibling directories. A build context, and
each local directory in `build.additional_contexts`, is narrowed by the
`.dockerignore` at its own root; images, `service:` references and URLs in
`additional_contexts` are left to the builder. Every local `develop.watch`
path travels too, whatever its action, so `docker compose watch` on the server
sees your edits; it is narrowed only by its own service's build `.dockerignore`,
as Compose watch itself is, and never by another service's. The rule's
`ignore` and `include` lists are not applied. `[sync] exclude` keeps paths local,
`[sync] include` sends paths an exclude or a `.dockerignore` would drop, and
`[sync] protect` excludes server-owned data from uploads, downloads and
deletion. Absolute paths and paths under `~` in Compose belong to the server.

Small changes travel over a persistent SSH connection. Larger files and new
directories use rsync. On Linux servers with Python 3.9 or later, server changes
are watched; otherwise they return on the next full comparison, about once a
minute. Restarts, reconnects and missed events also trigger a full comparison.

## Conflicts and missing history

Ulak does not merge or create conflict files. If both machines changed a file
differently since their last agreed content, Ulak keeps both copies, warns
about the conflict and skips the file until the copies match.

To resolve a conflict:

1. Find the file in `ulak sync` output. For conflicts the background service
   holds, `ulak status` lists the files, the dashboard's stack preview shows
   them, and `ulak docker compose` commands repeat the service's note. The
   full warning is in `service/service.log` under Ulak's state directory
   (`$XDG_STATE_HOME/ulak`, by default `~/.local/state/ulak`).
2. Keep one copy as it is:
   - `ulak sync --keep-local <path>` sends this machine's copy over the
     server's.
   - `ulak sync --keep-remote <path>` brings the server's copy home over the
     local one.

   Or merge by hand: find the server copy at the path named in the warning,
   inside the remote workspace shown by `ulak status`, make both copies
   contain the result you want, then run `ulak sync`.

Both flags are repeatable, and `<path>` is the file as the warning and
`ulak status` name it, relative to the synchronized root. Every name is
checked before anything is transferred. Ulak refuses the whole command if a
name is not in conflict (both copies changed since they last agreed, or they
differ with no agreed content on record), is under `[sync] protect`, is
absolute or contains `..`, or appears under both flags. The refusal says what
a plain `ulak sync` would do with that file. They cannot be combined with
`--dry-run`. Files you did not name stay held as before.

The chosen copy replaces only the copy the sync compared it with. If either
copy changes during that sync, Ulak keeps both, names the file and exits with
an error; run the command again. `--keep-remote` brings home regular files up
to 1 MiB over the persistent SSH connection and never writes through a
symlinked directory; copy a larger file by hand. A large `--keep-local` file
goes through rsync, with the limitation in
[Transfer and cache limits](#transfer-and-cache-limits).

A deletion is never a conflict, so neither flag applies to one. If you deleted
a file the server then changed, the server's copy comes back; delete it again
to delete it on the server. If the server deleted a file you changed, your
copy is sent back; Ulak never deletes a local file, so delete it yourself to
keep the deletion.

The background service writes `ulak status`, so a resolved file stays listed
there until the service compares the files again: when it notices the
change, and at most about a minute later.

Without agreed content on record for that server, uploads follow
`[sync] no_history`. This can happen after the state directory was wiped or
on a machine without that server's history:

- `send` (default) replaces the server copy with the local copy and warns for
  each replaced file.
- `hold` keeps both copies and reports a conflict.

Deletion follows separate rules; see [Deletion safety](#deletion-safety).

## Deletion safety

Ulak treats deletion as a separate operation from synchronization.

- It never runs `rsync --delete`.
- It never deletes a local file during a pull.
- A remote file is eligible for deletion only if Ulak recorded that it sent
  the file and the file is now absent locally. If the server's copy differs
  from the version both machines last agreed on, the server's edit wins: the
  deletion is not applied, the server's copy comes back to your checkout, and
  a warning names the file.
- With no agreed version on record for that file, deletion follows the record
  of the send alone, even if the server changed the file. The exception is a
  send that Ulak can tell never reached the server: the server's file then stays.
- If the server changed the structure of that file's path, so that a directory
  on the way became a symlink or a file, or the file itself is no longer a
  regular file or symlink, Ulak does not delete through it. It leaves the file
  on the server, stops tracking it and names it in a warning.
- If the server's copy cannot be read right now, because something is writing
  it or the SSH user may not read it, Ulak keeps it this time, names it with
  the reason and tries again on the next sync. If the server owns that file,
  add it to `[sync] protect`.
- Either way, every other deletion goes ahead and the sync continues.
- A pull does not overwrite a local change that has not reached the server.
- Ulak does not delete an unclaimed server-created file merely because no local
  copy exists.
- Protected paths never enter the deletion ledger, and a path protected after
  Ulak sent it is never deleted.
- More than 25 remote deletions require confirmation by default. Change the
  limit with `sync.max_delete` or `--max-delete`.
- A deletion the server itself refuses, for example for the file's
  permissions, an immutable flag or a read-only mount, leaves the file there.
  `ulak status`, `ulak doctor` and the service report the count and say that
  the limit is not the reason; a larger `--max-delete` changes nothing.
  `ulak sync --dry-run` lists the files. Make them removable on the server and
  sync again, or add them to `[sync] protect` to leave them there.

Each client and checkout gets its own remote workspace. Ulak locks the
workspace during changes and refuses if two clients claim the same workspace.
SSH host-key checking is never disabled.

## Previewing a sync

`ulak sync --dry-run` compares file contents on both machines, as a real
sync does, and lists what that sync would do without doing it:

- **would push**: files and directories it would upload.
- **would pull**: files it would bring home: what the server changed while
  your copy stayed as last synced, files the server created, and files you
  deleted that the server changed since. The server's edit wins over a
  deletion, so those files come back instead of being deleted.
- **would delete on the server**: files you deleted that Ulak sent earlier,
  less the ones the real sync would keep. Each kept file is named with the
  reason. A count over `sync.max_delete` (or `--max-delete`) warns that the
  real sync will ask first.
- **would hold**: conflicts, where both copies changed since they last
  agreed. Without agreed content on record, `[sync] no_history = "hold"`
  holds a differing file too, and `"send"` lists it for upload with a
  warning. Settle a conflict afterwards with `--keep-local` or
  `--keep-remote`; neither can be combined with `--dry-run`.

The sync itself changes nothing during a dry run. It does not touch project
files on either machine, does not create or change the remote workspace,
does not record what was sent or agreed, and does not save either digest
cache. `[sync] protect` paths are never listed. Before the first sync the
server holds none of the files, so everything is listed for upload. Because
the dry run does not save the digest caches, repeated dry runs may read more
files than a real sync. A dry run still writes Ulak's local audit log.

Files can still change between the preview and the sync, so the real sync
decides again.

Resolving the Compose model still requires a server connection and may upload
temporary Compose and environment files.

## Transfer and cache limits

- A file that goes through rsync is compared before the transfer, not as it
  is written. A program on the server that rewrites that file in between can
  lose its write. A batch can fall back to rsync because it includes a large
  file, a new directory or too many files, or because the persistent SSH
  connection is unavailable. Do not edit locally the files a running container
  rewrites.
- Ulak caches file digests on both machines and trusts an entry only while
  the file's device, inode, size, mode and timestamps are unchanged. That is
  stricter than rsync's quick check, which compares size and modification
  time only. On a network filesystem whose clock runs behind the machine that
  hashes its files, an entry can be trusted too early and miss a change.
  Either cache is safe to delete and costs one full read on the next sync.
  Here it is `workspaces/<id>/fingerprints/` in the state directory. On the
  server it is `.baseline/` beside the `workspace` directory that
  `ulak status` shows, whose parent directory is named `<id>`.
