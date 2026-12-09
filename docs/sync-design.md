# Sync design notes

This page is for contributors changing Ulak's sync code. It does not describe
how the code works; read the code for that. It records the reasons behind the
sync rules in [AGENTS.md](../AGENTS.md) that the code cannot show on its own,
so a change made for speed or simplicity does not remove a safeguard by
accident.

## The problem: one project, two copies

With Docker on your own machine there is one filesystem. A bind mount shows the
container the files you edit, and nothing is ever deleted because it is missing
somewhere else.

Ulak has two copies: the checkout on your machine and the workspace on the
server. Both sides write. You edit source files; containers write migrations,
lock files, build output and uploads. Sync carries changes both ways and must
never let one side destroy the other's work.

Three questions come up for every path, and they are answered separately:

- Does this path travel at all?
- May this server file be deleted?
- Did a copy change since both ends last agreed?

Keeping them separate is the core of the design. Equal content gives no right
to delete, and the right to delete says nothing about whose version is newer.

## What travels

- **`.gitignore` is never read.** Docker does not read it either: a bind mount
  and `COPY .` both see gitignored files. Honouring it would leave a generated
  config or build output missing on the server only.
- **Ignores win over the Compose footprint.** Pushing an excluded `./data` over
  a live database is the worse of the two possible mistakes.
- **Ignore patterns are expanded locally into literal paths.** Translating them
  into rsync's own pattern dialect diverges silently.

## Deletion

**Why not `rsync --delete`.** It removes a server file because the local side
does not have it. A file a container just created looks exactly the same.

So Ulak remembers which server paths it put there itself, and only those can
ever be deleted. Everything else is left alone, whoever made it.

**Directories are removed only when empty.** A directory the container has
since filled is no longer Ulak's to remove, and the failed removal is the right
outcome.

**The server's copy is checked before it is deleted.** If you delete a file
locally and a container has edited the server copy in the meantime, deleting it
would discard work nobody has seen. The server's edit wins and the file comes
back.

This protection has a limit. It works by comparing the server's copy with the
content both ends last agreed on. Where no such record exists there is nothing
to compare against, and the deletion goes ahead. Do not describe or rely on
"server edits always survive a local deletion".

**The check is repeated after a confirmation prompt.** A person can leave the
prompt open for any length of time, and the removal itself checks nothing.

## Whose claim is it

**Deletion rights are kept per server.** The same checkout syncing to two
servers has two independent remote copies. If they shared one record, server A
confirming a deletion would release the claim on server B too. B's stale file
would then look server-made, and the next pull from B would bring it home.

**A sync reports only what it saw.** A build of the whole directory and a
`docker run` mounting one subdirectory share a workspace but see different
parts of it. If each sync replaced the record with its own view, the narrow one
would release every claim the wide one made. Those files could never be removed
again, and a pull could plant one back after the user deleted it.

**When in doubt, keep the claim.** A stale claim leaves a file on the server. A
wrong release or a wrong deletion loses one still in use.

**The local lock is not a claim on the server.** It serializes work on one
machine. Two machines sharing a workspace cannot see each other's locks.

## Conflicts

**Decided by content, never by time.** Timestamps cannot tell an unsent local
edit from container output written after a restart. Each copy is compared with
the content both ends last agreed on, and a copy that moved away from it on
both sides is held, not overwritten.

File metadata is a hint for what to look at. It is never permission to
overwrite a different version.

**Agreement is recorded only when observed.** Even after a person picks a side,
the agreed content advances only once both ends are seen equal.

**Unreadable agreement state is an error, not an empty record.** Forgetting
what both ends agreed on would turn every conflict into a silent overwrite.

**The local and server digest caches must follow one rule.** If one end trusts
a cached digest that the other would recompute, the two ends disagree about
whether a file changed.

## Sending

**Claim before sending.** If the process dies between a send and its claim, a
file sits on the server that nothing will ever remove.

**A refusal and a lost answer are different.** A refusal proves nothing was
applied, so its claims are withdrawn: a claim on a server-made file would later
permit deleting it. A lost answer proves nothing either way, so its claims
stay: the files may be there.

**A refused send is never retried by another route.** The refusal means the
server's copy changed since it was last examined. Sending the same file through
a path that skips that check would overwrite the server's edit.

**Observe before transferring.** A save made during a transfer must still look
different afterwards, so it is sent again. Observing after the transfer would
acknowledge an edit that was never sent.

**A file that is changing while it is read is not sent.** Whichever version got
uploaded, no record would name it, and every later sync would treat it as the
server's edit.

## Pulling

**Creating and updating are separate.** A file Ulak claims may be updated
locally but never created: if it is missing, the user deleted it. A file the
server made may be created freely. Whether the local file exists must be
answered at the moment of writing, the only moment the answer is true.

**Pulls never create what Ulak could not remove again**, such as an empty
directory, and never delete anything local.

**Landing does not follow symlinks.** A pulled file is written through
directories Ulak does not control. Any local process can swap a directory for a
symlink between a check and the write, and a write by path name would follow it
out of the workspace. Checking twice does not close that gap; only holding the
directory open does.

**Server change notifications are hints.** They say where to look. They never
permit a write or a deletion on their own.

## Before changing sync code

- A faster path must make the same decision at the same moment. The dangerous
  pattern is deciding early and acting later.
- When unsure whether something may be deleted or overwritten, keep it. A stale
  file on the server is an annoyance; a lost one cannot be recovered.
