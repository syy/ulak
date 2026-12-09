//! The sync engine: one selection policy, bulk rsync and small-file streaming.
//!
//! Neighbouring modules own the parts this engine calls but does not
//! decide: resolve.rs (the copy a person chose), preview.rs (the dry
//! run's decisions and report), workspace.rs (the server directory's
//! identity and layout), inventory.rs (the server's file listing),
//! removal.rs (the removal script and its receipt) and rsync.rs (the
//! local binary, its floor, its itemized output and its failures).
//!
//! Profile: one rsync from the ANCHOR with --delay-updates
//! --partial-dir. Bulk pushes and existing-file pulls use the literal
//! excludes from walk.rs; creation pulls select unclaimed leaves through
//! selection.rs. Protect and footprint rules apply to both pull passes.
//!
//! Rule order is the whole design (rsync takes the FIRST match):
//!   0. partials  — rsync's own half-written blobs, ours to exclude
//!   1. held back — paths the pull must not carry home (see pull_back)
//!   2. protect   — server-owned data: never sent, never deleted
//!   3. ignores   — [sync] exclude/.dockerignore, expanded to literal paths
//!   4. footprint — the only paths allowed to travel, plus their parents
//!   5. `- *`     — everything else, which rsync then never descends into
//!
//! Rule 5 is what makes a small stack inside a multi-gigabyte monorepo
//! cost a 3 MB scan. Rule 3 beating rule 4 is deliberate: pushing an
//! excluded `./data` over a live database is the worse of the two
//! failures, and doctor reports any footprint path the ignores swallowed.
//!
//! The workspace runs BOTH ways, because a local bind mount does: your
//! edits go up, and whatever the container writes comes back down. The
//! one thing that is not symmetric is deletion — see ledger.rs. rsync
//! therefore never carries `--delete` here; the doomed set is computed
//! locally from the ledger and removed by an explicit, visible `rm`
//! (and, for the directories it leaves behind, an explicit `rmdir`).
//!
//! One sync sees ONE footprint, and several of them share a workspace:
//! `docker build .` and `docker run -v ./app:/app` hash the same root.
//! So a sync only ever tells the ledger two things — what it put there,
//! and what the server confirmed it lost — and never that the rest of the
//! workspace stopped existing, which it has no way of knowing.
//!
//! It says those two things to ONE DESTINATION'S ledger. Every receipt
//! this engine writes — the ever-synced mark, the pending-deletion
//! counter and the ledger itself — is keyed by workspace
//! AND ssh destination (`config::WorkspaceStateKey`), because the same
//! checkout syncing to two servers has two independent remote copies:
//! server A confirming a deletion says nothing about the file still
//! sitting on server B, and retiring B's claim on A's receipt is what
//! makes B's next pull carry that file home as if the server had made it.
//! The `WorkspaceLock` stays checkout-wide on purpose — both destinations
//! still pull into the same local tree, and that race is a different one.
//! `ledger.rs` owns the retirement rules themselves.
//!
//! The two directions share the profile, and the way DOWN departs from
//! it in one measured way: it is TWO passes, because a remote file the
//! ledger claims and one it does not have opposite rights here — the
//! first may be updated but never created, the second may be created
//! freely. `--existing` and `--ignore-existing` are how rsync is told
//! which is which, and rsync answers the existence question at the
//! instant of transfer, which is the only instant whose answer is true.
//! See `pull_back` for the deletions that were lost before it did.
//! The updating pass also carries `--update`, so an edit in flight
//! always beats the server's copy; the creating one has nothing to
//! overwrite and does not need it. Both carry `--prune-empty-dirs`, so
//! the pull can never plant a directory that ulak — which deletes
//! nothing local — could not take back.
//!
//! Do not give the existing-file pass the entire tree via --files-from.
//! rsync 3.5.0 builds an implied include list for a remote sender and
//! checks each received name against it (flist.c: recv_file_entry).
//! Reproduce with tens of thousands of unchanged files: rsync -rltpz
//! --from0 --no-recursive --files-from=- --update --existing
//! --prune-empty-dirs host:tree/ tree/, feeding every leaf on stdin.
//! Sampling the receiver lands in check_filter/rule_matches; ordinary
//! recursive traversal avoids this all-pairs check. --existing supplies
//! the receiving-side safety, so enumerating local leaves adds cost
//! without adding that guarantee.
//!
//! Warm sessions retain the selected local paths and their inode, size,
//! mode, nanosecond mtime and ctime. Watcher notices carry paths; unchanged
//! observations cost no transfer. Small regular files use the persistent
//! stream.rs channel — replaces of known leaves, and for bounded structural
//! change (new or removed leaves under known directories, which walk.rs
//! rescans alone and `rescanned_plan` splices into the last full plan)
//! creates and guarded unlinks in the same exchange, with the ledger
//! claiming before the exchange and retiring on its receipt. Large files,
//! unknown ancestors and failed batches use the checksum-selected rsync
//! path and the removal script. A file a save moves while the channel
//! reads it does not (`stream::NotAdded::Moving`): rsync would upload
//! whichever version it read, no record would name it, and every later
//! sync would hold the file as the server's edit. The warm path defers it
//! to the next turn (`Session::deferred`), a structural batch steps aside
//! to the full reconcile, and the full push reads it again a few times
//! and then holds it for the next sync (`add_settled`). Only an
//! acknowledged batch updates the pre-transfer observations. One exchange
//! is one round trip; stream.rs owns why that beats an rsync.
//! Directory or rule changes, restarts, ledger writes and missed events require a full
//! reconcile. With a healthy remote index, the idle deadline audits local
//! metadata on a background thread instead of blocking saves behind a full
//! rsync. observer.rs audits remote metadata independently too. Missing
//! capabilities and invalidated indexes retain full reconciliation.
//! Content ancestors live in baseline.rs, independently of the warm index.
//! Full pushes hold differing remote edits, pulls hold differing local edits;
//! divergence with no agreed content is held by a pull and follows
//! `[sync] no_history` on a push (`baseline::may_push`). Warm streaming checks
//! the expected remote ancestor before replacement. Metadata is a scheduling
//! hint, never permission to overwrite a different remote version.
//! Snapshots precede transfers:
//! a save made during one remains different and must be sent again.
//! A missed watcher event or restart leaves such a save to the next full
//! survey, which compares content rather than seconds; no push window or
//! catch-up pass is kept, because a content survey needs neither.
//!
//! A full reconcile is ONE survey: one walk, and one fingerprint of every
//! selected leaf on each end, read through the digest caches hashcache.rs
//! governs. The survey is also the transfer selection. rsync is handed
//! exactly the differing names — under `--checksum`, so a same-size save
//! in the same second cannot hide — plus the synced directories missing
//! or re-moded on the server, and traverses the tree only when more than
//! `EXACT_PASS_LIMIT` leaves differ. A restart used to hash both ends
//! twice and run two `--checksum` traversals; one survey now feeds push
//! and pull. The push folds what it confirmed back into the survey, so
//! the pull reads nothing a second time.
//! The server's file inventory for the creating pull is listed while this
//! machine hashes; the server's fingerprints come after the local hashing,
//! because they are asked for by difference against its digests
//! (`Survey::take`). Synced directories are surveyed too, so a push names
//! only the ones missing or re-moded; and the previous transfer leases are
//! retired in the round trip that prepares the workspace. The differing
//! leaves themselves, when small and under existing directories, go over
//! the persistent channel too — creates and guarded replaces up, reads
//! landed under the survey's stamps down — and the channel then stays
//! open for the warm session. A quiet restart is therefore one survey and
//! no rsync; a busy one is one exchange each way.
//! A PUSH batch the helper refuses applied nothing, and what happens next
//! is decided by the reason, never by handing the same selection to rsync:
//! `RSYNC_CAN` names the limits of the channel that rsync covers, every
//! other reason is the server having moved since the survey and holds the
//! leaf as a conflict (`split_refusal`). A refused pull read falls back to
//! the `--existing` / `--ignore-existing` passes by design: a read writes
//! nothing on the server, and those passes decide at the instant of
//! writing, as the channel's landing does. The ledger claims before the
//! exchange, and `fresh_claims` says which of those claims to retire when
//! a refusal proves nothing was applied — a claim on a server-born file is
//! a licence to delete it later. A LOST receipt proves nothing either
//! way, so the claims stand beside the sent content, recorded as
//! unconfirmed before every exchange on both paths
//! (`unconfirmed_sends`, `baseline::State::unconfirmed`); before a claimed row is
//! deleted, `never_landed` compares that record with the server's copy
//! and retires the claim instead when the send never arrived. A replace
//! of a claimed leaf is recorded only once its receipt is lost, and only
//! when the name has agreed content (`attempted`): an acknowledged save
//! writes no extra state, and a claim with no agreed content stays the
//! ledger's word rather than turning into a send that never landed.
//!
//! A held conflict is a successful reconcile, so it is reported as data,
//! not only as a warning: `SyncReport::conflicts` names every leaf the
//! push held with neither copy chosen (`conflicts_among`) or held for a
//! refusal. A warm session keeps the last full survey's list, adds what a
//! watcher notice finds diverged and drops what a guarded send or an
//! equal notice settles (`settle_conflicts`); only those prove it.
//!
//! A person settles a held conflict by naming the copy to keep
//! (`ulak sync --keep-local/--keep-remote`); resolve.rs owns judging the
//! names and taking the chosen side, through this module's one push and
//! its channel.
//!
//! A claimed row deleted here whose server copy changed since the last
//! agreed content (`moved_on_the_server`) is not deleted and does not stop
//! the sync: the server's edit wins. A server copy ulak itself sent
//! without a receipt is not such a change. `retire_moved` marks the file
//! as returning (`baseline::State::returning`), retires the claim and
//! names the file, and every other deletion goes ahead. Whichever pull
//! lands the file next claims it again and ends the return
//! (`claim_returned`): this sync's, the `pull_back` after a passthrough,
//! build or run, or the service's `pull_changes`. A second local deletion
//! is then judged like any other. The mark is durable because that pull
//! is often a later command's. Handed from push to pull in memory it
//! reached only `ulak sync`, and under `ulak docker compose` the file came
//! home unclaimed, so each later deletion of it was silently undone. Every
//! claim a push makes ends a return too, and so does a pull that sees the
//! server without the file (`returns_the_server_lost`);
//! `baseline::State::returning` lists what else does.
//!
//! The judgements read the server and delete nothing, so `push` makes
//! them before the budget counts the rows (`judge_doomed`). It makes them
//! again right before the removal when a person confirmed an over-budget
//! list: the prompt has no time limit, and the removal script's `rm -f`
//! checks nothing. One request reads every doomed row (`read_doomed`), and
//! baseline.py answers each with its copy or with why it cannot be judged
//! (`baseline::Copies`), so no row stops the others. A row whose path the
//! server restructured, with a parent that is no longer a real directory
//! or a leaf that is neither a regular file nor a symlink, stays on the
//! server, untracked from then on (`retire_restructured`): ulak does not
//! delete through such a path. A row that cannot be read right now, such
//! as a file being written or one the SSH user may not read, keeps its
//! claim and is judged again by the next sync (`hold_unreadable`); the
//! claim keeps it out of the pull's creating pass. Neither stops the sync,
//! and no directory row above either kind is removed that round
//! (`spare_dirs_above`). The removal script keeps any row with a symlink
//! on its way as well (`removal::removal_script`). A read the helper
//! never answers is an SSH failure like any other. A dry run makes the
//! same split without retiring anything (`preview::preview_deletions`).
//! A `[sync] protect` path is never doomed, even when it was claimed
//! before it was protected (`doomed_files`).
//! A removal the server confirms leaves no agreed content behind
//! (`forget_removed`). The warm path's rsync fallback reads its doomed
//! rows after its upload, right before the removal, and steps aside to the
//! full reconcile for a row the server changed, whether that read or the
//! helper's refused unlink finds it.
//!
//! A dry run is the same survey with nothing written (`Survey::read`,
//! `dry_run`); preview.rs decides and words what the real sync would do
//! over it, with the selections and judgements above, and retires nothing.
//!
//! Deletion budget: the doomed set is known exactly and up front, so
//! within budget it is applied, and over budget it is either confirmed
//! (a terminal) or reported and left pending (the background daemon).
//! A file the removal round itself leaves on the server is pending too,
//! for a reason no budget answers; the count is recorded with its reason
//! (`Unapplied`) and `pending_note` names the way out of each.
//! Human retry commands are rendered from the same `Project` the transfer
//! used. The first explicit sync can fail before Desired exists; dropping a
//! nonstandard `-f`, or dropping `--dry-run`, would make its way out either
//! unusable or unexpectedly mutating.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result};

use crate::config::Project;
use crate::footprint::Footprint;
use crate::inventory::{inventory_in_background, inventory_scope, remote_files};
use crate::ledger;
use crate::preview::{Said, preview_lines, preview_sync};
use crate::removal::{Removal, parse_removal, removal_script};
use crate::resolve::{KEEP_LOCAL, KEEP_REMOTE, Resolve, dry_run_refusal, take_sides};
use crate::rsync::{Event, local_rsync, map_rsync_failure, parse_itemized};
use crate::ssh::Ssh;
use crate::ui::{self, fail};
use crate::walk;
use crate::workspace::{Layout, ensure_workspace, workspace_exists};

pub struct SyncOptions {
    pub dry_run: bool,
    pub max_delete_override: Option<crate::config::DeleteBudget>,
    pub quiet: bool,
    pub over_budget: OverBudget,
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub enum OverBudget {
    #[default]
    Ask,
    Report,
}

#[derive(Debug, Default)]
pub struct SyncReport {
    pub pushed: usize,
    pub deleted: usize,
    pub pulled: usize,
    pub pending_deletions: usize,
    /// Why they were not applied; it says nothing while the count is zero.
    pub pending_why: Unapplied,
    /// Files held because both ends moved since the content they last
    /// agreed on (or have none on record under `no_history = "hold"`),
    /// or because the server moved under a send: both copies kept and
    /// neither chosen. Sorted and deduplicated. A held file is still a
    /// successful reconcile, so without this the service reported
    /// nothing and the conflict lived only in its log.
    pub conflicts: Vec<String>,
}

/// Why a deletion a sync listed is still on the server. The two have
/// nothing in common but the count, and opposite ways out.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Unapplied {
    /// More rows than the deletion budget allows, so no removal was tried:
    /// raising the budget for one sync applies them.
    #[default]
    OverBudget,
    /// The removal round ran and the server still holds the file
    /// (`removal::Removal::kept_files`): its `rm` was refused, a parent
    /// became a symlink after the judgement, or the receipt never came
    /// back. The budget was never in the way, so a larger one runs the
    /// same round to the same end.
    Kept,
}

/// The sentence about deletions still on the server, and its way out.
pub struct PendingNote {
    pub fact: String,
    /// The whole next step, as a person reads it.
    pub next: String,
    /// The first command of that step alone, for a report's `fix`.
    pub command: String,
}

/// What the service, `status` and `doctor` say about `count` deletions a
/// sync listed and left, in one place so the three cannot name different
/// steps. Measured against a real server: with two files its `rm` refused
/// under a budget of 25, all three named `--max-delete=2`, and running it
/// listed the two, removed neither and left the warning standing.
///
/// A kept file has no command that clears it from here. The dry run names
/// it; then either the server lets go of it and an ordinary sync removes
/// it, or it is the server's to keep and `[sync] protect` says so, which
/// takes it out of every doomed set (`doomed_files`).
pub fn pending_note(
    count: usize,
    why: Unapplied,
    root_command: impl Fn(&[&str]) -> String,
) -> PendingNote {
    match why {
        Unapplied::OverBudget => {
            let budget = format!("--max-delete={count}");
            let command = root_command(&["sync", &budget]);
            PendingNote {
                fact: format!(
                    "{count} file(s) the project no longer has are still on the server (over the deletion budget)"
                ),
                next: format!("clear them when ready: {command}"),
                command,
            }
        }
        Unapplied::Kept => {
            let command = root_command(&["sync", "--dry-run"]);
            let sync = root_command(&["sync"]);
            PendingNote {
                fact: format!(
                    "{count} file(s) the project no longer has are still on the server, which did not confirm removing them (the deletion budget is not what holds them)"
                ),
                next: format!(
                    "list them: {command}   then make them removable there (permissions, an immutable flag, a read-only mount) and run: {sync}   or leave them there for good with [sync] protect"
                ),
                command,
            }
        }
    }
}

/// A successfully reconciled selection, held only by the service that
/// observed it. No cache on disk is trusted after a restart. A foreground
/// writer changes the ledger stamp and invalidates the selection too.
#[derive(Default)]
pub struct Session {
    signature: String,
    observed: std::collections::BTreeMap<PathBuf, crate::selection::Stamp>,
    ledger: Option<crate::selection::Stamp>,
    pending_deletions: usize,
    pending_why: Unapplied,
    /// The last full survey's conflicts, kept current by the warm turns
    /// that see a path settle or diverge (`settle_conflicts`).
    conflicts: std::collections::BTreeSet<String>,
    children: std::collections::BTreeMap<PathBuf, std::collections::BTreeSet<std::ffi::OsString>>,
    owned: std::collections::BTreeSet<PathBuf>,
    stream: Option<crate::stream::Client>,
    stream_unavailable: bool,
    watcher: Option<crate::observer::Watcher>,
    plan: walk::WalkReport,
    audit: Option<std::thread::JoinHandle<std::collections::BTreeSet<PathBuf>>>,
    deferred: std::collections::BTreeSet<PathBuf>,
    common: Option<crate::baseline::State>,
}

impl Session {
    pub fn indexed(&self) -> bool {
        self.watcher.as_ref().is_some_and(|w| w.healthy())
    }

    pub fn pending(&self) -> bool {
        self.watcher.as_ref().is_some_and(|w| w.pending())
            || self.audit.as_ref().is_some_and(|a| a.is_finished())
            || !self.deferred.is_empty()
    }

    pub fn audit(&mut self) {
        if self.audit.is_none() {
            let observed = self.observed.clone();
            let children = self.children.clone();
            self.audit = Some(std::thread::spawn(move || {
                observed
                    .into_iter()
                    .filter_map(|(path, previous)| {
                        if children.get(&path).is_some_and(|before| {
                            directory_children(&path).as_ref() == Some(before)
                        }) {
                            return None;
                        }
                        (crate::selection::Stamp::read(&path).as_ref() != Some(&previous))
                            .then_some(path)
                    })
                    .collect()
            }));
        }
    }
}

fn ledger_stamp(state: &crate::config::WorkspaceStateKey) -> Option<crate::selection::Stamp> {
    crate::intent::workspace_state_dir_path(state)
        .and_then(|p| crate::selection::Stamp::read(&p.join("ledger")))
}

fn settle_conflicts<'a>(
    session: &mut Session,
    anchor: &std::path::Path,
    sent: impl IntoIterator<Item = &'a PathBuf>,
) {
    for path in sent {
        if let Some(name) = crate::invocation::anchor_rel(anchor, path) {
            session.conflicts.remove(&name);
        }
    }
}

// Observe before the transfer: observing after it would acknowledge an edit made mid-transfer.
pub fn reconcile_changes(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    opts: &SyncOptions,
    session: &mut Session,
    paths: Option<&std::collections::BTreeSet<PathBuf>>,
) -> Result<SyncReport> {
    if opts.dry_run {
        *session = Session::default();
        return reconcile_once(project, fp, ssh, opts, &Resolve::default());
    }
    let signature = format!(
        "{}:{:?}:{}",
        ssh.dest,
        project.config.sync,
        serde_json::to_string(fp)?
    );
    let state = project.state_key(&ssh.dest);
    let mut paths = paths.cloned();
    if let Some(paths) = &mut paths {
        paths.append(&mut session.deferred);
    }
    if session.audit.as_ref().is_some_and(|a| a.is_finished())
        && let Some(audit) = session.audit.take()
    {
        match (audit.join(), &mut paths) {
            (Ok(changed), Some(paths)) => paths.extend(changed),
            (Err(_), _) => paths = None,
            _ => {}
        }
    }
    if session.watcher.as_ref().is_some_and(|w| !w.healthy()) {
        paths = None;
    }
    let candidates = paths
        .as_ref()
        .filter(|_| session.signature == signature && session.ledger == ledger_stamp(&state))
        .and_then(|paths| changed_leaves(&fp.anchor, session, paths));
    if let Some(mut changed) = candidates {
        if changed.is_empty() {
            return pull_changes(project, fp, ssh, opts, session);
        }
        let deadline = crate::proc::Budget::new(crate::proc::RECONCILE);
        let result = transfer_changed(project, fp, ssh, session, &mut changed).and_then(|events| {
            events.map(Ok).unwrap_or_else(|| {
                let rsync = local_rsync()?;
                let names: Vec<String> = changed
                    .keys()
                    .filter_map(|p| crate::invocation::anchor_rel(&fp.anchor, p))
                    .collect();
                let selected = names
                    .iter()
                    .map(|p| p.as_bytes().to_vec())
                    .collect::<Vec<_>>();
                let Some(mut common) = session.common.take() else {
                    return Err(content_conflict("the common-content state is unavailable"));
                };
                let local = crate::baseline::local(&fp.anchor, &selected)?;
                let remote =
                    crate::baseline::remote(ssh, &project.remote_dir(), &selected, &deadline)?;
                if local.iter().any(|(p, l)| {
                    !crate::baseline::may_push(
                        project.config.sync.no_history,
                        common.get(p),
                        l.as_ref(),
                        remote.get(p).and_then(Option::as_ref),
                    )
                }) {
                    return Err(content_conflict("a selected file changed on the server"));
                }
                say_what_no_history_sends(local.keys(), &common.entries, &local, &remote);
                let events = offer_again(&rsync, project, ssh, fp, &names, &deadline)?.or_fail()?;
                remember_common(&mut common, ssh, project, fp, &selected, &deadline)?;
                session.common = Some(common);
                Ok(events)
            })
        });
        match result {
            Ok(events) => {
                settle_conflicts(session, &fp.anchor, changed.keys());
                session.observed.extend(changed);
                let mut report = render_events(&events, opts.quiet);
                report.pending_deletions = session.pending_deletions;
                report.pending_why = session.pending_why;
                // Continuous typing must not starve unrelated server output.
                // At most one bounded reverse batch follows each local batch.
                let reverse = pull_changes(project, fp, ssh, opts, session)?;
                report.pulled += reverse.pulled;
                report.conflicts = reverse.conflicts;
                return Ok(report);
            }
            Err(e) => {
                *session = Session::default();
                return Err(e);
            }
        }
    }
    if session.signature == signature
        && session.ledger == ledger_stamp(&state)
        && let Some(paths) = paths.as_ref()
        && let Some(report) = reconcile_structure(project, fp, ssh, opts, session, paths)?
    {
        return Ok(report);
    }
    *session = Session::default();
    let plan = checked_plan(project, fp)?;
    let (roots, pruned) = inventory_scope(&project.sync_rules().protect, fp, &plan.excludes);
    // Subscribe before reconciling: output written during the transfer must reach the next turn.
    let pending = crate::observer::Watcher::start(
        ssh,
        &project.remote_dir(),
        &serde_json::json!({"roots": roots, "pruned": pruned}),
    )
    .map_err(|error| ui::dim(&ui::flatten(&error)))
    .ok();
    let deadline = crate::proc::Budget::new(crate::proc::RECONCILE);
    let started = std::time::SystemTime::now();
    let (mut survey, doomed, doomed_dirs) = prepare(project, fp, ssh, plan, true, &deadline)?;
    let mut observed: std::collections::BTreeMap<_, _> = survey
        .cache
        .stamps()
        .map(|(name, stamp)| (fp.anchor.join(name), stamp.clone()))
        .collect();
    for dir in survey
        .plan
        .kept_dirs
        .iter()
        .filter_map(|p| std::str::from_utf8(p).ok())
        .map(|p| fp.anchor.join(p))
        .chain(fp.watch_dirs())
    {
        if let Some(stamp) = crate::selection::Stamp::read(&dir) {
            observed.insert(dir, stamp);
        }
    }
    let children = observed
        .keys()
        .filter(|p| p.is_dir())
        .filter_map(|p| directory_children(p).map(|c| (p.clone(), c)))
        .collect();
    let watcher = pending.and_then(|pending| {
        pending
            .ready(&crate::proc::Budget::new(crate::proc::STREAM))
            .map_err(|error| ui::dim(&ui::flatten(&error)))
            .ok()
    });
    let mut channel = None;
    let report = transfer(
        project,
        fp,
        ssh,
        opts,
        &mut survey,
        doomed,
        doomed_dirs,
        started,
        &deadline,
        &mut channel,
    )?;
    survey.finish()?;
    let owned = ledger::synced_files(&state)
        .iter()
        .filter_map(|p| std::str::from_utf8(p).ok())
        .map(|p| fp.anchor.join(p))
        .collect();
    *session = Session {
        signature,
        observed,
        ledger: ledger_stamp(&state),
        pending_deletions: report.pending_deletions,
        pending_why: report.pending_why,
        conflicts: report.conflicts.iter().cloned().collect(),
        children,
        owned,
        stream: channel,
        stream_unavailable: false,
        watcher,
        plan: survey.plan,
        audit: None,
        deferred: std::collections::BTreeSet::new(),
        common: Some(survey.common),
    };
    Ok(report)
}

fn reconcile_structure(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    opts: &SyncOptions,
    session: &mut Session,
    paths: &std::collections::BTreeSet<PathBuf>,
) -> Result<Option<SyncReport>> {
    if session.common.is_none()
        || paths.iter().any(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".dockerignore") || n == "ulak.toml")
        })
    {
        return Ok(None);
    }
    let Some((plan, scopes)) = rescanned_plan(&project.sync_rules(), fp, &session.plan, paths)?
    else {
        return Ok(None);
    };
    let state = project.state_key(&ssh.dest);
    let mut doomed = doomed_files(project, &state, &fp.anchor, &plan.kept);
    if !doomed_directories(project, &state, &fp.anchor).is_empty()
        || !opts
            .max_delete_override
            .unwrap_or(project.config.sync.max_delete)
            .allows(doomed.len())
    {
        return Ok(None);
    }
    let within = |path: &std::path::Path| scopes.iter().any(|s| path.starts_with(s));
    // Nothing replaces the session's observations until the transfer succeeds, or a failed
    // send would look already sent.
    let mut observed = std::collections::BTreeMap::new();
    let mut selected = Vec::new();
    for raw in &plan.kept {
        let name = std::str::from_utf8(raw)?;
        let path = fp.anchor.join(name);
        if !within(&path) {
            continue;
        }
        let Some(stamp) = crate::selection::Stamp::read(&path) else {
            return Ok(None);
        };
        if session.observed.get(&path) != Some(&stamp) {
            if !std::fs::symlink_metadata(&path)?.is_file()
                || !path
                    .parent()
                    .is_some_and(|p| session.children.contains_key(p))
            {
                return Ok(None);
            }
            selected.push(raw.clone());
        }
        observed.insert(path, stamp);
    }
    if selected.len() + doomed.len() > 128 {
        return Ok(None);
    }
    // Captured before network work so a sibling created mid-transfer stays visible to the audit.
    let mut children = std::collections::BTreeMap::new();
    for path in plan
        .kept_dirs
        .iter()
        .filter_map(|p| std::str::from_utf8(p).ok())
        .map(|p| fp.anchor.join(p))
        .filter(|p| within(p))
        .chain(fp.watch_dirs())
    {
        let Some(stamp) = crate::selection::Stamp::read(&path) else {
            return Ok(None);
        };
        let Some(names) = directory_children(&path) else {
            return Ok(None);
        };
        observed.insert(path.clone(), stamp);
        children.insert(path, names);
    }
    let deadline = crate::proc::Budget::new(crate::proc::RECONCILE);
    let Some(mut common) = session.common.take() else {
        return Ok(None);
    };
    let mut report = SyncReport::default();
    let streamed = match stream_structure(
        project,
        fp,
        ssh,
        session,
        &mut common,
        &state,
        &selected,
        &doomed,
        &observed,
        opts.quiet,
    ) {
        Ok(Structure::Applied(streamed)) => Some(streamed),
        Ok(Structure::Rsync) => None,
        Ok(Structure::Full) => {
            session.common = Some(common);
            return Ok(None);
        }
        Err(e) => {
            session.common = Some(common);
            return Err(e);
        }
    };
    let rsync_needed = streamed.is_none();
    if let Some(streamed) = streamed {
        report = streamed;
    } else {
        let local = crate::baseline::local(&fp.anchor, &selected)?;
        let Ok(remote) = crate::baseline::remote(ssh, &project.remote_dir(), &selected, &deadline)
        else {
            session.common = Some(common);
            return Ok(None);
        };
        if local.iter().any(|(p, l)| {
            !crate::baseline::may_push(
                project.config.sync.no_history,
                common.get(p),
                l.as_ref(),
                remote[p].as_ref(),
            )
        }) {
            return Err(content_conflict(
                "a changed path has different server content",
            ));
        }
        say_what_no_history_sends(local.keys(), &common.entries, &local, &remote);
    }
    if rsync_needed && !selected.is_empty() {
        let rsync = local_rsync()?;
        let pass = rsync_pass_dir(
            &rsync,
            project,
            fp,
            ssh,
            &plan.excludes,
            &[],
            &["--checksum"],
            Direction::Up,
            Some(&selected),
            &deadline,
        )?;
        let claimed = claim(&selected, &[], &pass.events);
        ledger::store(&state, &fp.anchor, &claimed, &[], &[]);
        common.end_return(&claimed)?;
        report = render_events(&pass.or_fail()?, opts.quiet);
        remember_common(&mut common, ssh, project, fp, &selected, &deadline)?;
    }
    if rsync_needed && !doomed.is_empty() {
        // Judged after the upload, right before `rm -f`, so a rewrite the upload set off is seen;
        // a moved row steps aside before anything is written.
        let copies = read_doomed(ssh, project, &doomed, &deadline)?;
        if !split_moved(doomed.clone(), &common, &copies.remote)
            .1
            .is_empty()
        {
            session.common = Some(common);
            return Ok(None);
        }
        doomed = set_aside(
            &state,
            &fp.anchor,
            &project.inv.project_dir,
            &mut common,
            &copies,
            doomed,
        )?;
        doomed = retire_never_landed(&state, &fp.anchor, &mut common, &copies.remote, doomed)?;
        if !doomed.is_empty() {
            let removal = delete_remote(ssh, project, &doomed, &[])?;
            ledger::store(&state, &fp.anchor, &[], &removal.files, &[]);
            forget_removed(&mut common, &removal.files)?;
            report.deleted = removal.count;
            report.pending_deletions = removal.kept_files;
            report.pending_why = Unapplied::Kept;
        }
    }
    session.observed.retain(|p, _| !within(p));
    session.observed.extend(observed);
    session.children.retain(|p, _| !within(p));
    session.children.extend(children);
    session.owned = ledger::synced_files(&state)
        .iter()
        .filter_map(|p| std::str::from_utf8(p).ok())
        .map(|p| fp.anchor.join(p))
        .collect();
    session.ledger = ledger_stamp(&state);
    session.plan = plan;
    session.common = Some(common);
    session.pending_deletions = report.pending_deletions;
    session.pending_why = report.pending_why;
    crate::invocation::record_pending_deletions(
        &state,
        report.pending_deletions,
        report.pending_why,
    );
    let sent: Vec<PathBuf> = selected
        .iter()
        .filter_map(|raw| std::str::from_utf8(raw).ok())
        .map(|name| fp.anchor.join(name))
        .collect();
    settle_conflicts(session, &fp.anchor, sent.iter());
    let reverse = pull_changes(project, fp, ssh, opts, session)?;
    report.pulled += reverse.pulled;
    report.conflicts = reverse.conflicts;
    Ok(Some(report))
}

fn pull_changes(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    opts: &SyncOptions,
    session: &mut Session,
) -> Result<SyncReport> {
    let notices = match session.watcher.as_mut() {
        Some(watcher) => watcher.take(),
        None => Some(Vec::new()),
    };
    let Some(notices) = notices else {
        return reconcile_changes(project, fp, ssh, opts, session, None);
    };
    let excluded = crate::selection::Excludes::new(session.plan.excludes.clone());
    let mut existing = Vec::new();
    let mut invented = Vec::new();
    let mut acknowledge = Vec::new();
    let mut deferred = Vec::new();
    for notice in notices {
        if excluded.contains(notice.path.as_bytes()) {
            continue;
        }
        if notice.deleted {
            let path = fp.anchor.join(&notice.path);
            if !session.owned.contains(&path) && !path.try_exists()? {
                // A returning file the server deleted must end its return, or its mark
                // claims the next same-named file.
                if let Some(common) = session.common.as_mut() {
                    common.end_return([notice.path.as_str()])?;
                }
                continue;
            }
            // The notice never authorizes a local rm.
            return reconcile_changes(project, fp, ssh, opts, session, None);
        }
        let path = fp.anchor.join(&notice.path);
        let current = crate::selection::Stamp::read(&path);
        if session.observed.get(&path) != current.as_ref() {
            session.deferred.insert(path);
            deferred.push(notice);
            continue;
        }
        if session.observed.contains_key(&path) {
            if notice.matches(&path).is_some() {
                session.conflicts.remove(&notice.path);
                continue;
            }
            let local = crate::baseline::fingerprint(&path)?;
            let remote = notice.content();
            let base = session.common.as_ref().and_then(|s| s.get(&notice.path));
            if !crate::baseline::may_pull(base, local.as_ref(), remote.as_ref()) {
                ui::warn(&format!(
                    "sync conflict: {} — both copies are preserved",
                    notice.path
                ));
                session.conflicts.insert(notice.path.clone());
                continue;
            }
            session.conflicts.remove(&notice.path);
            existing.push(notice.path.as_bytes().to_vec());
            acknowledge.push(notice);
        } else if !session.owned.contains(&path) && current.is_none() {
            invented.push(notice.path.as_bytes().to_vec());
            // A new local path must pass walk.rs first: an ignore may apply only now.
        }
    }
    if let Some(watcher) = session.watcher.as_mut() {
        watcher.retain(deferred);
    }
    let mut report = SyncReport {
        pending_deletions: session.pending_deletions,
        pending_why: session.pending_why,
        conflicts: session.conflicts.iter().cloned().collect(),
        ..SyncReport::default()
    };
    if existing.is_empty() && invented.is_empty() {
        return Ok(report);
    }
    let (mut events, new_events) =
        match stream_pull(project, fp, ssh, session, &existing, &invented)? {
            Some(landed) => landed,
            None => {
                let rsync = local_rsync()?;
                let budget = crate::proc::Budget::new(crate::proc::RECONCILE);
                let refreshed = rsync_pass_dir(
                    &rsync,
                    project,
                    fp,
                    ssh,
                    &session.plan.excludes,
                    &[],
                    &["--checksum", "--update", "--existing", "--prune-empty-dirs"],
                    Direction::Down,
                    Some(&existing),
                    &budget,
                )?
                .or_fail()?;
                let created = rsync_pass_dir(
                    &rsync,
                    project,
                    fp,
                    ssh,
                    &session.plan.excludes,
                    &[],
                    &["--ignore-existing", "--prune-empty-dirs"],
                    Direction::Down,
                    Some(&invented),
                    &budget,
                )?
                .or_fail()?;
                (refreshed, created)
            }
        };
    say_what_slipped_past_the_ignores(project, fp, &new_events);
    // Record the landed content before claiming, or the next local deletion reads as a server edit.
    if let Some(common) = session.common.as_mut() {
        let landed = landed_back(common, &new_events);
        if !landed.is_empty() {
            let rows: Vec<Vec<u8>> = landed.iter().map(|p| p.as_bytes().to_vec()).collect();
            let budget = crate::proc::Budget::new(crate::proc::RECONCILE);
            remember_common(common, ssh, project, fp, &rows, &budget)?;
            let state = project.state_key(&ssh.dest);
            claim_returned(&state, &fp.anchor, common, &landed)?;
            session
                .owned
                .extend(landed.iter().map(|p| fp.anchor.join(p)));
            session.ledger = ledger_stamp(&state);
        }
    }
    events.extend(new_events);
    for notice in acknowledge {
        let path = fp.anchor.join(&notice.path);
        if let Some(stamp) = notice.matches(&path) {
            if let Some(common) = session.common.as_mut() {
                common.record(std::collections::BTreeMap::from([(
                    notice.path.clone(),
                    notice.content(),
                )]))?;
            }
            session.observed.insert(path, stamp);
        }
    }
    report.pulled = events
        .iter()
        .filter(|e| matches!(e, Event::Push(p) if !p.ends_with('/')))
        .count();
    Ok(report)
}

enum Structure {
    Applied(SyncReport),
    Rsync,
    Full,
}

#[allow(clippy::too_many_arguments)]
fn stream_structure(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    session: &mut Session,
    common: &mut crate::baseline::State,
    state: &crate::config::WorkspaceStateKey,
    selected: &[Vec<u8>],
    doomed: &[String],
    observed: &std::collections::BTreeMap<PathBuf, crate::selection::Stamp>,
    quiet: bool,
) -> Result<Structure> {
    if session.stream_unavailable {
        return Ok(Structure::Rsync);
    }
    let mut batch = crate::stream::Batch::new();
    for raw in selected {
        let name = std::str::from_utf8(raw)?;
        let path = fp.anchor.join(name);
        let Some(stamp) = observed.get(&path) else {
            return Ok(Structure::Rsync);
        };
        let create = !session.owned.contains(&path);
        match batch.add(&fp.anchor, &path, stamp, create) {
            Ok(()) => {}
            Err(crate::stream::NotAdded::Moving) => return Ok(Structure::Full),
            Err(crate::stream::NotAdded::Unfit) => return Ok(Structure::Rsync),
        }
    }
    for name in doomed {
        let Some(expected) = common.get(name).cloned() else {
            return Ok(Structure::Rsync);
        };
        if batch.unlink(name.clone(), Some(expected)).is_none() {
            return Ok(Structure::Rsync);
        }
    }
    if batch.is_empty() {
        return Ok(Structure::Applied(SyncReport::default()));
    }
    batch.guard(&common.entries);
    let accepted = batch.contents();
    let written = batch.written();
    // Claimed before the exchange beside an unconfirmed record; a refusal retires both,
    // a lost receipt leaves both standing.
    let fresh = fresh_claims(&written, |name| {
        session.owned.contains(&fp.anchor.join(name))
    });
    // The unconfirmed record first: a failed write must never leave a claim without it.
    let sends = unconfirmed_sends(&fresh, common, &accepted);
    common.record_unconfirmed(sends.clone())?;
    ledger::store(state, &fp.anchor, &written, &[], &[]);
    let budget = crate::proc::Budget::new(crate::proc::STREAM);
    let result =
        open_stream(project, ssh, session, &budget).and_then(|client| client.send(batch, &budget));
    match result {
        Ok(applied) if applied.refused.is_empty() => {
            common.record(accepted)?;
            common.end_return(&written)?;
            ledger::store(state, &fp.anchor, &[], &applied.deleted, &[]);
            let events: Vec<Event> = applied.changed.into_iter().map(Event::Push).collect();
            let mut report = render_events(&events, quiet);
            report.deleted = applied.deleted.len();
            if !quiet {
                for p in &applied.deleted {
                    ui::dim(&format!("- {p}"));
                }
            }
            Ok(Structure::Applied(report))
        }
        Ok(applied) => {
            ledger::store(state, &fp.anchor, &[], &fresh, &[]);
            common.settle(&fresh)?;
            if applied
                .refused
                .iter()
                .any(|(p, why)| doomed.contains(p) && why == "unreadable")
            {
                return Ok(Structure::Rsync);
            }
            if applied.refused.iter().any(|(p, _)| doomed.contains(p)) {
                return Ok(Structure::Full);
            }
            Err(content_conflict(&format!(
                "the server's copy of {} {}",
                applied.refused[0].0, applied.refused[0].1
            )))
        }
        Err(error) => {
            // No receipt: the batch may have applied, so the fresh claims and their record stand.
            let replaced = attempted(common, &accepted)
                .into_iter()
                .filter(|(p, _)| !sends.contains_key(p))
                .collect();
            let recorded = common.record_unconfirmed(replaced);
            revoke_stream(project, ssh, session)?;
            recorded?;
            Err(error)
        }
    }
}

fn stream_pull(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    session: &mut Session,
    existing: &[Vec<u8>],
    invented: &[Vec<u8>],
) -> Result<Option<(Vec<Event>, Vec<Event>)>> {
    if session.stream_unavailable {
        return Ok(None);
    }
    let mut batch = crate::stream::Batch::new();
    for raw in existing.iter().chain(invented) {
        if batch.read(String::from_utf8(raw.clone())?).is_none() {
            return Ok(None);
        }
    }
    let budget = crate::proc::Budget::new(crate::proc::STREAM);
    let result =
        open_stream(project, ssh, session, &budget).and_then(|client| client.send(batch, &budget));
    match result {
        Ok(applied) if applied.refused.is_empty() => {
            let mut refreshed = Vec::new();
            let mut created = Vec::new();
            for pulled in &applied.pulled {
                let path = fp.anchor.join(&pulled.path);
                let known = existing
                    .iter()
                    .any(|e| e.as_slice() == pulled.path.as_bytes());
                let expected = session.observed.get(&path);
                if known != expected.is_some() {
                    continue;
                }
                if crate::stream::land(&fp.anchor, pulled, expected)?.is_some() {
                    let events = if known { &mut refreshed } else { &mut created };
                    events.push(Event::Push(pulled.path.clone()));
                }
            }
            Ok(Some((refreshed, created)))
        }
        Ok(_) => Ok(None),
        Err(error) => {
            revoke_stream(project, ssh, session)?;
            Err(error)
        }
    }
}

fn open_stream<'a>(
    project: &Project,
    ssh: &Ssh,
    session: &'a mut Session,
    budget: &crate::proc::Budget,
) -> Result<&'a mut crate::stream::Client> {
    if session.stream.is_none() {
        session.stream = Some(crate::stream::Client::connect(
            ssh,
            &project.remote_dir(),
            &project.remote_workspace_root(),
            budget,
        )?);
    }
    session.stream.as_mut().ok_or_else(|| {
        fail!("the persistent transfer channel was not opened")
            .now("run ulak sync to reconcile with rsync")
            .into_err()
    })
}

// Retire the remote lease after a transport failure so buffered bytes cannot land behind
// the rsync repair.
fn revoke_stream(project: &Project, ssh: &Ssh, session: &mut Session) -> Result<()> {
    session.stream = None;
    session.stream_unavailable = true;
    crate::stream::fence(
        ssh,
        &project.remote_workspace_root(),
        &crate::proc::Budget::new(crate::proc::STREAM),
    )
}

fn transfer_changed(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    session: &mut Session,
    changed: &mut std::collections::BTreeMap<PathBuf, crate::selection::Stamp>,
) -> Result<Option<Vec<Event>>> {
    if session.stream_unavailable {
        return Ok(None);
    }
    let (batch, moving) = crate::stream::prepare(&fp.anchor, changed);
    for path in moving {
        changed.remove(&path);
        session.deferred.insert(path);
    }
    let Some(mut batch) = batch else {
        return Ok(None);
    };
    if batch.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let Some(common) = session.common.as_ref() else {
        return Err(fail!("the common-content state is unavailable")
            .now("run ulak sync before retrying the transfer")
            .into_err());
    };
    batch.guard(&common.entries);
    let accepted = batch.contents();
    let budget = crate::proc::Budget::new(crate::proc::STREAM);
    let result =
        open_stream(project, ssh, session, &budget).and_then(|client| client.send(batch, &budget));
    match result {
        Ok(applied) if applied.refused.is_empty() => {
            if let Some(common) = session.common.as_mut() {
                common.record(accepted)?;
            }
            Ok(Some(applied.changed.into_iter().map(Event::Push).collect()))
        }
        // A content refusal applied nothing: a conflict for the survey, not a transport failure.
        Ok(applied) => Err(content_conflict(&format!(
            "the server's copy of {} {}",
            applied.refused[0].0, applied.refused[0].1
        ))),
        Err(error) => {
            let recorded = session.common.as_mut().map_or(Ok(()), |common| {
                let replaced = attempted(common, &accepted);
                common.record_unconfirmed(replaced)
            });
            revoke_stream(project, ssh, session)?;
            recorded?;
            Err(error)
        }
    }
}

fn changed_leaves(
    anchor: &std::path::Path,
    session: &Session,
    paths: &std::collections::BTreeSet<PathBuf>,
) -> Option<std::collections::BTreeMap<PathBuf, crate::selection::Stamp>> {
    let mut changed = std::collections::BTreeMap::new();
    for path in paths {
        if !session.observed.contains_key(path)
            && !session.owned.contains(path)
            && std::fs::symlink_metadata(path)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            continue;
        }
        let previous = session.observed.get(path)?;
        let current = crate::selection::Stamp::read(path)?;
        if let Some(before) = session.children.get(path) {
            // Some watcher backends report a directory instead of its changed child, and a stable
            // directory mtime says nothing about writes inside existing files.
            if paths.iter().any(|p| p != path && p.starts_with(path))
                && directory_children(path).as_ref() == Some(before)
            {
                continue;
            }
            return None;
        }
        if previous == &current {
            continue;
        }
        let name = path.file_name()?.to_str()?;
        if name.ends_with(".dockerignore")
            || name == "ulak.toml"
            || !path.starts_with(anchor)
            || !std::fs::symlink_metadata(path).ok()?.is_file()
        {
            return None;
        }
        changed.insert(path.clone(), current);
    }
    Some(changed)
}

fn directory_children(
    path: &std::path::Path,
) -> Option<std::collections::BTreeSet<std::ffi::OsString>> {
    std::fs::read_dir(path)
        .ok()?
        .map(|e| e.map(|e| e.file_name()))
        .collect::<std::io::Result<_>>()
        .ok()
}

pub fn reconcile_once(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    opts: &SyncOptions,
    resolve: &Resolve,
) -> Result<SyncReport> {
    let deadline = crate::proc::Budget::new(crate::proc::RECONCILE);
    if opts.dry_run {
        if !resolve.is_empty() {
            return Err(dry_run_refusal(resolve.flag()));
        }
        return run_sync(project, fp, ssh, opts, &deadline);
    }
    resolve.refuse_protected(&project.sync_rules().protect)?;
    let plan = checked_plan(project, fp)?;
    let (report, mut survey) = reconcile_full(project, fp, ssh, opts, plan, &deadline, resolve)?;
    let unresolved = resolve.settled(&survey, opts.quiet);
    survey.finish()?;
    resolve.fail_unresolved(&unresolved, project)?;
    Ok(report)
}

fn reconcile_full(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    opts: &SyncOptions,
    plan: walk::WalkReport,
    deadline: &crate::proc::Budget,
    resolve: &Resolve,
) -> Result<(SyncReport, Survey)> {
    let started = std::time::SystemTime::now();
    let (mut survey, doomed, doomed_dirs) = prepare(project, fp, ssh, plan, true, deadline)?;
    let mut channel = None;
    take_sides(
        project,
        fp,
        ssh,
        resolve,
        &mut survey,
        &doomed,
        &mut channel,
    )?;
    let report = transfer(
        project,
        fp,
        ssh,
        opts,
        &mut survey,
        doomed,
        doomed_dirs,
        started,
        deadline,
        &mut channel,
    )?;
    Ok((report, survey))
}

#[allow(clippy::too_many_arguments)]
fn transfer(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    opts: &SyncOptions,
    survey: &mut Survey,
    doomed: Vec<String>,
    doomed_dirs: Vec<String>,
    started: std::time::SystemTime,
    deadline: &crate::proc::Budget,
    channel: &mut Option<crate::stream::Client>,
) -> Result<SyncReport> {
    let mut report = push(
        project,
        fp,
        ssh,
        opts,
        survey,
        doomed,
        doomed_dirs,
        deadline,
        channel,
    )?;
    let back = pull(
        project,
        fp,
        ssh,
        opts.quiet,
        survey,
        deadline,
        Some(started),
        channel,
    )?;
    report.pulled += back.pulled;
    Ok(report)
}

pub(crate) enum Sent {
    Applied(crate::stream::Applied),
    Refused(Vec<(String, String)>),
    Unavailable,
    Lost,
}

pub(crate) fn channel_send(
    project: &Project,
    ssh: &Ssh,
    channel: &mut Option<crate::stream::Client>,
    batch: crate::stream::Batch,
) -> Result<Sent> {
    let budget = crate::proc::Budget::new(crate::proc::STREAM);
    if channel.is_none() {
        match crate::stream::Client::connect(
            ssh,
            &project.remote_dir(),
            &project.remote_workspace_root(),
            &budget,
        ) {
            Ok(client) => *channel = Some(client),
            Err(error) => {
                ui::dim(&ui::flatten(&error));
                return Ok(Sent::Unavailable);
            }
        }
    }
    let Some(client) = channel.as_mut() else {
        return Ok(Sent::Unavailable);
    };
    match client.send(batch, &budget) {
        Ok(applied) if applied.refused.is_empty() => Ok(Sent::Applied(applied)),
        Ok(applied) => Ok(Sent::Refused(applied.refused)),
        Err(error) => {
            ui::dim(&ui::flatten(&error));
            *channel = None;
            crate::stream::fence(ssh, &project.remote_workspace_root(), &budget)?;
            Ok(Sent::Lost)
        }
    }
}

// Refusals naming a channel limit, not a server move: only these may fall back to rsync.
// "needs rsync" is a pull's answer; on a push it would mean the helper skipped its comparison.
const RSYNC_CAN: &[&str] = &["missing parent"];

fn split_refusal(
    selected: &[String],
    refused: &[(String, String)],
) -> (Vec<String>, Vec<(String, String)>) {
    let held: Vec<(String, String)> = refused
        .iter()
        .filter(|(_, reason)| !RSYNC_CAN.contains(&reason.as_str()))
        .cloned()
        .collect();
    let rsync = selected
        .iter()
        .filter(|p| !held.iter().any(|(h, _)| h == *p))
        .cloned()
        .collect();
    (rsync, held)
}

// Retired when a refusal proves nothing applied: a claim on a server-held file licenses
// deleting it.
fn fresh_claims(written: &[Vec<u8>], claimed: impl Fn(&str) -> bool) -> Vec<String> {
    written
        .iter()
        .filter_map(|w| std::str::from_utf8(w).ok())
        .filter(|name| !claimed(name))
        .map(str::to_owned)
        .collect()
}

pub(crate) struct Survey {
    pub(crate) plan: walk::WalkReport,
    pub(crate) local: crate::baseline::Contents,
    pub(crate) remote: crate::baseline::Contents,
    pub(crate) local_dirs: crate::baseline::Contents,
    pub(crate) remote_dirs: crate::baseline::Contents,
    pub(crate) listing: Option<Vec<u8>>,
    returning_when_listed: std::collections::BTreeSet<String>,
    pub(crate) common: crate::baseline::State,
    pub(crate) cache: crate::hashcache::Cache,
    conflicts: std::collections::BTreeSet<String>,
    pub(crate) overwrite: std::collections::BTreeMap<String, String>,
}

// rsync's receiver checks each name against the implied --files-from include list,
// so past this many names one traversal is cheaper.
const EXACT_PASS_LIMIT: usize = 4096;

impl Survey {
    fn take(
        project: &Project,
        fp: &Footprint,
        ssh: &Ssh,
        plan: walk::WalkReport,
        for_pull: bool,
        deadline: &crate::proc::Budget,
    ) -> Result<Survey> {
        Self::take_in(project, fp, ssh, plan, for_pull, true, deadline)
    }

    fn read(
        project: &Project,
        fp: &Footprint,
        ssh: &Ssh,
        plan: walk::WalkReport,
        deadline: &crate::proc::Budget,
    ) -> Result<(Survey, bool)> {
        if workspace_exists(ssh, project)? {
            let survey = Self::take_in(project, fp, ssh, plan, true, false, deadline)?;
            return Ok((survey, true));
        }
        let state = project.state_key(&ssh.dest);
        let common = crate::baseline::State::load(&state, &fp.anchor)?;
        let mut cache = crate::hashcache::Cache::open(&state, &fp.anchor);
        let local = cache.local(&fp.anchor, &plan.kept)?;
        let local_dirs = crate::baseline::directories(&fp.anchor, &plan.kept_dirs)?;
        let absent = |c: &crate::baseline::Contents| -> crate::baseline::Contents {
            c.keys().map(|p| (p.clone(), None)).collect()
        };
        let survey = Survey {
            remote: absent(&local),
            remote_dirs: absent(&local_dirs),
            plan,
            local,
            local_dirs,
            listing: Some(Vec::new()),
            returning_when_listed: common.returning_names(),
            common,
            cache,
            conflicts: std::collections::BTreeSet::new(),
            overwrite: std::collections::BTreeMap::new(),
        };
        Ok((survey, false))
    }

    fn take_in(
        project: &Project,
        fp: &Footprint,
        ssh: &Ssh,
        plan: walk::WalkReport,
        for_pull: bool,
        persist: bool,
        deadline: &crate::proc::Budget,
    ) -> Result<Survey> {
        let state = project.state_key(&ssh.dest);
        let common = crate::baseline::State::load(&state, &fp.anchor)?;
        let returning_when_listed = common.returning_names();
        let mut cache = crate::hashcache::Cache::open(&state, &fp.anchor);
        // The cache is written before any answer can fail, so a mid-hash change costs one retry.
        let listing =
            for_pull.then(|| inventory_in_background(project, fp, ssh, &plan.excludes, deadline));
        let local = cache.local(&fp.anchor, &plan.kept);
        if persist {
            cache.save();
        }
        let local = local?;
        let local_dirs = crate::baseline::directories(&fp.anchor, &plan.kept_dirs)?;
        let answer = crate::baseline::survey_in_background(
            ssh,
            &project.remote_dir(),
            &crate::baseline::remote_cache(project),
            &local,
            &local_dirs,
            !persist,
            deadline,
        );
        let answer = answer.join().map_err(|_| {
            fail!("the server content comparison did not finish")
                .now("run ulak sync again; neither copy was chosen")
                .into_err()
        })??;
        let listing = listing
            .map(|handle| {
                handle.join().map_err(|_| {
                    fail!("the server's file inventory did not finish")
                        .now("run ulak sync again")
                        .into_err()
                })?
            })
            .transpose()?;
        let (remote, remote_dirs) = answer.merge(&local, &local_dirs)?;
        Ok(Survey {
            plan,
            local,
            remote,
            local_dirs,
            remote_dirs,
            listing,
            returning_when_listed,
            common,
            cache,
            conflicts: std::collections::BTreeSet::new(),
            overwrite: std::collections::BTreeMap::new(),
        })
    }

    pub(crate) fn ancestors(&self) -> std::borrow::Cow<'_, crate::baseline::Contents> {
        if self.overwrite.is_empty() {
            return std::borrow::Cow::Borrowed(&self.common.entries);
        }
        let mut base = self.common.entries.clone();
        base.extend(
            self.overwrite
                .iter()
                .map(|(p, c)| (p.clone(), Some(c.clone()))),
        );
        std::borrow::Cow::Owned(base)
    }

    fn confirm(
        &mut self,
        ssh: &Ssh,
        project: &Project,
        fp: &Footprint,
        names: &[Vec<u8>],
        deadline: &crate::proc::Budget,
    ) -> Result<()> {
        if names.is_empty() {
            return Ok(());
        }
        let remote = crate::baseline::remote_in_background(
            ssh,
            &project.remote_dir(),
            &crate::baseline::remote_cache(project),
            names,
            deadline,
        );
        let local = self.cache.local(&fp.anchor, names);
        let (local, remote) = (local?, gathered(remote)?);
        self.common
            .record(crate::baseline::equal(&local, &remote))?;
        self.local.extend(local);
        self.remote.extend(remote);
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.cache.save();
        self.common.compact()
    }
}

fn gathered(
    remote: std::thread::JoinHandle<Result<crate::baseline::Contents>>,
) -> Result<crate::baseline::Contents> {
    remote.join().map_err(|_| {
        fail!("the server content comparison did not finish")
            .now("run ulak sync again; neither copy was chosen")
            .into_err()
    })?
}

pub(crate) fn push_selection(
    no_history: crate::config::NoHistory,
    base: &crate::baseline::Contents,
    local: &crate::baseline::Contents,
    remote: &crate::baseline::Contents,
) -> (Vec<String>, Vec<String>) {
    let mut held = Vec::new();
    let mut selected = Vec::new();
    for (p, l) in local {
        let r = remote.get(p).and_then(Option::as_ref);
        if !crate::baseline::may_push(
            no_history,
            base.get(p).and_then(Option::as_ref),
            l.as_ref(),
            r,
        ) {
            held.push(p.clone());
        } else if l.is_some() && l.as_ref() != r {
            selected.push(p.clone());
        }
    }
    (held, selected)
}

pub(crate) fn dir_selection(
    local: &crate::baseline::Contents,
    remote: &crate::baseline::Contents,
) -> Vec<String> {
    local
        .iter()
        .filter(|(p, l)| l.is_some() && l.as_ref() != remote.get(*p).and_then(Option::as_ref))
        .map(|(p, _)| p.clone())
        .collect()
}

pub(crate) fn pull_selection(
    base: &crate::baseline::Contents,
    local: &crate::baseline::Contents,
    remote: &crate::baseline::Contents,
) -> (Vec<String>, Vec<String>) {
    let mut held = Vec::new();
    let mut selected = Vec::new();
    for (p, l) in local {
        let r = remote.get(p).and_then(Option::as_ref);
        if !crate::baseline::may_pull(base.get(p).and_then(Option::as_ref), l.as_ref(), r) {
            held.push(p.clone());
        } else if r.is_some() && l.as_ref() != r {
            selected.push(p.clone());
        }
    }
    (held, selected)
}

pub(crate) fn conflicts_among(
    held: &[String],
    base: &crate::baseline::Contents,
    local: &crate::baseline::Contents,
    remote: &crate::baseline::Contents,
) -> Vec<String> {
    let mut out: Vec<String> = held
        .iter()
        .filter(|p| {
            !crate::baseline::may_pull(
                base.get(*p).and_then(Option::as_ref),
                local.get(*p).and_then(Option::as_ref),
                remote.get(*p).and_then(Option::as_ref),
            )
        })
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

pub fn run_sync(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    opts: &SyncOptions,
    deadline: &crate::proc::Budget,
) -> Result<SyncReport> {
    let plan = checked_plan(project, fp)?;
    if opts.dry_run {
        return dry_run(project, fp, ssh, opts, plan, deadline);
    }
    let (mut survey, doomed, doomed_dirs) = prepare(project, fp, ssh, plan, false, deadline)?;
    let report = push(
        project,
        fp,
        ssh,
        opts,
        &mut survey,
        doomed,
        doomed_dirs,
        deadline,
        &mut None,
    )?;
    survey.finish()?;
    Ok(report)
}

fn dry_run(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    opts: &SyncOptions,
    plan: walk::WalkReport,
    deadline: &crate::proc::Budget,
) -> Result<SyncReport> {
    let state = project.state_key(&ssh.dest);
    let budget = opts
        .max_delete_override
        .unwrap_or(project.config.sync.max_delete);
    let doomed = doomed_files(project, &state, &fp.anchor, &plan.kept);
    let doomed_dirs = doomed_directories(project, &state, &fp.anchor);
    let (survey, on_server) = Survey::read(project, fp, ssh, plan, deadline)?;
    let copies = if !on_server || doomed.is_empty() {
        Some(crate::baseline::Copies {
            remote: doomed.iter().map(|p| (p.clone(), None)).collect(),
            ..Default::default()
        })
    } else {
        match read_doomed(ssh, project, &doomed, deadline) {
            Ok(copies) => Some(copies),
            Err(error) => {
                ui::warn(&format!(
                    "could not read the server's copies of the files a sync would delete, so every deletion is listed; a real sync stops on the same error: {}",
                    ui::flatten(&error)
                ));
                None
            }
        }
    };
    let preview = preview_sync(
        project.config.sync.no_history,
        &survey,
        &ledger::synced_files(&state),
        doomed,
        doomed_dirs,
        copies.as_ref(),
        |name| {
            std::fs::symlink_metadata(fp.anchor.join(name))
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        },
    )?;
    if !opts.quiet {
        let keep_local = crate::management::root_command(project, &["sync", KEEP_LOCAL, "PATH"]);
        let keep_remote = crate::management::root_command(project, &["sync", KEEP_REMOTE, "PATH"]);
        for said in preview_lines(&preview, &keep_local, &keep_remote) {
            match said {
                Said::Heading(line) => ui::info(&line),
                Said::Item(line) => ui::dim(&line),
                Said::Warn(line) => ui::warn(&line),
            }
        }
    }
    let report = preview.report();
    summarize(&report, opts.quiet, true, budget);
    let files = preview.delete.iter().filter(|p| !p.ends_with('/')).count();
    if !budget.allows(files) {
        ui::warn(&format!(
            "{files} deletions exceed the budget of {budget} — a real sync will ask first"
        ));
    }
    Ok(report)
}

fn doomed_files(
    project: &Project,
    state: &crate::config::WorkspaceStateKey,
    anchor: &std::path::Path,
    kept: &[Vec<u8>],
) -> Vec<String> {
    let protect = project.sync_rules().protect;
    let mut doomed = ledger::doomed(state, anchor, kept);
    doomed.retain(|row| !walk::protected(&protect, row));
    doomed
}

fn doomed_directories(
    project: &Project,
    state: &crate::config::WorkspaceStateKey,
    anchor: &std::path::Path,
) -> Vec<String> {
    let protect = project.sync_rules().protect;
    let mut doomed = ledger::doomed_dirs(state, anchor);
    doomed.retain(|row| !walk::protected(&protect, row));
    doomed
}

fn prepare(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    plan: walk::WalkReport,
    for_pull: bool,
    deadline: &crate::proc::Budget,
) -> Result<(Survey, Vec<String>, Vec<String>)> {
    let state = project.state_key(&ssh.dest);
    let mut doomed = doomed_files(project, &state, &fp.anchor, &plan.kept);
    // Directories stay out of the budget: `rmdir` refuses a directory that holds anything.
    let mut doomed_dirs = doomed_directories(project, &state, &fp.anchor);
    on_layout(
        ensure_workspace(ssh, project)?,
        &state,
        &mut doomed,
        &mut doomed_dirs,
    );
    let survey = Survey::take(project, fp, ssh, plan, for_pull, deadline)?;
    Ok((survey, doomed, doomed_dirs))
}

#[allow(clippy::too_many_arguments)]
fn push(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    opts: &SyncOptions,
    survey: &mut Survey,
    doomed: Vec<String>,
    mut doomed_dirs: Vec<String>,
    deadline: &crate::proc::Budget,
    channel: &mut Option<crate::stream::Client>,
) -> Result<SyncReport> {
    let rsync_bin = local_rsync()?;
    let state = project.state_key(&ssh.dest);
    let budget = opts
        .max_delete_override
        .unwrap_or(project.config.sync.max_delete);
    let events = push_and_claim(
        &rsync_bin, project, fp, ssh, survey, &state, deadline, channel,
    )?;
    let mut report = render_events(&events, opts.quiet);
    report.conflicts = survey.conflicts.iter().cloned().collect();
    // Judged before the budget counts: a row the sync keeps must not be counted, prompted for
    // or recorded as pending.
    let copies = read_doomed(ssh, project, &doomed, deadline)?;
    let mut doomed = judge_doomed(
        &state,
        &fp.anchor,
        &project.inv.project_dir,
        &mut survey.common,
        &copies,
        doomed,
    )?;
    doomed_dirs = spare_dirs_above(doomed_dirs, &copies);
    if doomed.is_empty() && doomed_dirs.is_empty() {
        crate::invocation::record_pending_deletions(&state, 0, Unapplied::default());
        summarize(&report, opts.quiet, false, budget);
        return Ok(report);
    }

    if !budget.allows(doomed.len()) {
        if opts.over_budget == OverBudget::Report {
            report.pending_deletions = doomed.len();
            report.pending_why = Unapplied::OverBudget;
            crate::invocation::record_pending_deletions(
                &state,
                doomed.len(),
                Unapplied::OverBudget,
            );
            summarize(&report, opts.quiet, false, budget);
            return Ok(report);
        }
        if !confirm_deletions(&doomed, budget)? {
            crate::invocation::record_pending_deletions(
                &state,
                doomed.len(),
                Unapplied::OverBudget,
            );
            let review = crate::management::root_command(project, &["sync", "--dry-run"]);
            let budget_arg = format!("--max-delete={}", doomed.len());
            let delete = crate::management::root_command(project, &["sync", &budget_arg]);
            return Err(fail!(
                "sync stopped: {} server-side deletions exceed the budget of {budget} \
                 (files were pushed; nothing was deleted)",
                doomed.len()
            )
            .now(format!("review the list: {review}"))
            .now(format!("delete them: {delete}"))
            .now("or mark server-owned paths as protect in ulak.toml")
            .into_err());
        }
        // The prompt has no time limit and `rm -f` compares nothing: read and judge again now.
        let copies = read_doomed(ssh, project, &doomed, deadline)?;
        doomed = judge_doomed(
            &state,
            &fp.anchor,
            &project.inv.project_dir,
            &mut survey.common,
            &copies,
            doomed,
        )?;
        doomed_dirs = spare_dirs_above(doomed_dirs, &copies);
    }

    // Listed after both judgements, so an unapplied deletion is never shown as removed.
    if !opts.quiet {
        for p in &doomed {
            ui::dim(&format!("- {p}"));
        }
        for d in &doomed_dirs {
            ui::dim(&format!("- {d}/"));
        }
    }
    let removal = delete_remote(ssh, project, &doomed, &doomed_dirs)?;
    forget_removed(&mut survey.common, &removal.files)?;
    report.deleted += removal.count;
    summarize(&report, opts.quiet, false, budget);
    // Only what the server really lost is unclaimed: a refused `rmdir` leaves its directory.
    ledger::store(&state, &fp.anchor, &[], &removal.files, &removal.dirs);
    // What the server KEPT is a deletion this sync listed and did not
    // apply, and the number is the only way `status` and `doctor` learn
    // of it. Writing 0 here said "clean" while the workspace held files
    // the project had deleted — for good, since every later sync lists
    // them again and reports the same zero. The budget let these through
    // and the server kept them, and the record says which (`Unapplied`).
    report.pending_deletions = removal.kept_files;
    report.pending_why = Unapplied::Kept;
    crate::invocation::record_pending_deletions(&state, removal.kept_files, Unapplied::Kept);
    Ok(report)
}

fn read_doomed(
    ssh: &Ssh,
    project: &Project,
    doomed: &[String],
    deadline: &crate::proc::Budget,
) -> Result<crate::baseline::Copies> {
    crate::baseline::verdicts(ssh, &project.remote_dir(), doomed, deadline)
}

fn judge_doomed(
    state: &crate::config::WorkspaceStateKey,
    anchor: &std::path::Path,
    project_dir: &std::path::Path,
    common: &mut crate::baseline::State,
    copies: &crate::baseline::Copies,
    doomed: Vec<String>,
) -> Result<Vec<String>> {
    let doomed = set_aside(state, anchor, project_dir, common, copies, doomed)?;
    let doomed = retire_never_landed(state, anchor, common, &copies.remote, doomed)?;
    retire_moved(state, anchor, common, &copies.remote, doomed)
}

pub(crate) fn split_verdicts(
    doomed: Vec<String>,
    copies: &crate::baseline::Copies,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let (mut read, mut restructured, mut held) = (Vec::new(), Vec::new(), Vec::new());
    for row in doomed {
        if copies.structural.contains_key(&row) {
            restructured.push(row);
        } else if copies.held.contains_key(&row) {
            held.push(row);
        } else {
            read.push(row);
        }
    }
    (read, restructured, held)
}

fn set_aside(
    state: &crate::config::WorkspaceStateKey,
    anchor: &std::path::Path,
    project_dir: &std::path::Path,
    common: &mut crate::baseline::State,
    copies: &crate::baseline::Copies,
    doomed: Vec<String>,
) -> Result<Vec<String>> {
    let (doomed, restructured, held) = split_verdicts(doomed, copies);
    retire_restructured(state, anchor, common, copies, &restructured)?;
    hold_unreadable(copies, &held, |rel| {
        walk::as_written(project_dir, anchor, rel)
    });
    Ok(doomed)
}

fn retire_restructured(
    state: &crate::config::WorkspaceStateKey,
    anchor: &std::path::Path,
    common: &mut crate::baseline::State,
    copies: &crate::baseline::Copies,
    restructured: &[String],
) -> Result<()> {
    if restructured.is_empty() {
        return Ok(());
    }
    common.end_return(restructured)?;
    common.settle(restructured)?;
    ledger::store(state, anchor, &[], restructured, &[]);
    ui::warn(&restructured_warning(copies, restructured));
    Ok(())
}

fn restructured_warning(copies: &crate::baseline::Copies, restructured: &[String]) -> String {
    let rows: Vec<String> = restructured
        .iter()
        .map(|p| format!("{p} ({})", copies.structural[p]))
        .collect();
    let them = if restructured.len() == 1 {
        "it"
    } else {
        "them"
    };
    format!(
        "the server changed the structure of the path to {}, so ulak left {them} there and stopped tracking {them}; your deletion was not applied",
        rows.join(", ")
    )
}

fn hold_unreadable(
    copies: &crate::baseline::Copies,
    held: &[String],
    as_written: impl Fn(&str) -> String,
) {
    if let Some(warning) = held_warning(copies, held, as_written) {
        ui::warn(&warning);
    }
}

fn held_warning(
    copies: &crate::baseline::Copies,
    held: &[String],
    as_written: impl Fn(&str) -> String,
) -> Option<String> {
    if held.is_empty() {
        return None;
    }
    let rows: Vec<String> = held
        .iter()
        .map(|p| format!("{p} ({})", copies.held[p].why))
        .collect();
    let them = if held.len() == 1 { "it" } else { "them" };
    let mut warning = format!(
        "ulak could not read the server's copy of {} and left {them} there; your deletion waits, and the next sync tries again",
        rows.join(", ")
    );
    let denied: Vec<String> = held
        .iter()
        .filter(|p| copies.held[*p].denied)
        .map(|p| as_written(p))
        .collect();
    if !denied.is_empty() {
        warning.push_str(&format!(
            "; if the server owns {}, add {} to [sync] protect in ulak.toml",
            denied.join(", "),
            if denied.len() == 1 { "it" } else { "them" }
        ));
    }
    Some(warning)
}

// `rmdir -p` resolves every component, so a row under a parent turned symlink would remove
// a directory wherever the symlink points.
pub(crate) fn spare_dirs_above(
    doomed_dirs: Vec<String>,
    copies: &crate::baseline::Copies,
) -> Vec<String> {
    doomed_dirs
        .into_iter()
        .filter(|dir| {
            !copies
                .structural
                .keys()
                .chain(copies.held.keys())
                .any(|row| walk::protect_covers(dir, row))
        })
        .collect()
}

// A re-layout empties the workspace: stale rows would exclude the server's work from
// `pull_back` and mix two anchors in one ledger.
fn on_layout(
    layout: Layout,
    state: &crate::config::WorkspaceStateKey,
    doomed: &mut Vec<String>,
    doomed_dirs: &mut Vec<String>,
) {
    if layout != Layout::Relaid {
        return;
    }
    ledger::forget(state);
    doomed.clear();
    doomed_dirs.clear();
}

const SETTLE_TRIES: usize = 3;
const SETTLE_PAUSE: std::time::Duration = std::time::Duration::from_millis(10);

fn add_settled(
    batch: &mut crate::stream::Batch,
    anchor: &std::path::Path,
    path: &std::path::Path,
    create: bool,
) -> std::result::Result<(), crate::stream::NotAdded> {
    let mut attempt = 1;
    loop {
        let stamp = crate::selection::Stamp::read(path).ok_or(crate::stream::NotAdded::Unfit)?;
        match batch.add(anchor, path, &stamp, create) {
            Err(crate::stream::NotAdded::Moving) if attempt < SETTLE_TRIES => {
                attempt += 1;
                std::thread::sleep(SETTLE_PAUSE);
            }
            done => return done,
        }
    }
}

// The only way up: what lands on the server is claimed in the same function.
#[allow(clippy::too_many_arguments)]
fn push_and_claim(
    rsync_bin: &PathBuf,
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    survey: &mut Survey,
    state: &crate::config::WorkspaceStateKey,
    deadline: &crate::proc::Budget,
    channel: &mut Option<crate::stream::Client>,
) -> Result<Vec<Event>> {
    let base = survey.ancestors();
    let (mut held, selected) = push_selection(
        project.config.sync.no_history,
        &base,
        &survey.local,
        &survey.remote,
    );
    say_what_no_history_sends(&selected, &base, &survey.local, &survey.remote);
    let conflicts = conflicts_among(&held, &base, &survey.local, &survey.remote);
    drop(base);
    for p in conflicts {
        ui::warn(&format!(
            "sync conflict: {p} — both copies are preserved; make their contents agree to resume syncing this file"
        ));
        survey.conflicts.insert(p);
    }
    survey
        .common
        .record(crate::baseline::equal(&survey.local, &survey.remote))?;
    let mut confirmed = false;
    let pass = if selected.len() > EXACT_PASS_LIMIT {
        // The traversal judges by size and second; `--checksum` is owed only when a selected leaf
        // already has a server copy.
        let existing = selected
            .iter()
            .any(|p| survey.remote.get(p).is_some_and(Option::is_some));
        rsync_pass(
            rsync_bin,
            project,
            fp,
            ssh,
            &survey.plan.excludes,
            &held,
            if existing { &["--checksum"] } else { &[] },
            deadline,
        )?
    } else {
        let dirs = dir_selection(&survey.local_dirs, &survey.remote_dirs);
        let mut for_rsync = selected.clone();
        let mut streamed = None;
        if dirs.is_empty() && !selected.is_empty() {
            let mut batch = crate::stream::Batch::new();
            // Under the current stamp, not the survey's: the record names exactly the bytes sent.
            let mut fits = true;
            let mut moving = Vec::new();
            for p in &selected {
                let create = !survey.remote.get(p).is_some_and(Option::is_some);
                match add_settled(&mut batch, &fp.anchor, &fp.anchor.join(p), create) {
                    Ok(()) => {}
                    Err(crate::stream::NotAdded::Moving) => moving.push(p.clone()),
                    Err(crate::stream::NotAdded::Unfit) => fits = false,
                }
            }
            for p in moving {
                ui::warn(&format!(
                    "{p} changed while it was being read and was not sent; the next sync sends it"
                ));
                for_rsync.retain(|r| *r != p);
                held.push(p);
            }
            if fits && !batch.is_empty() {
                // Guarded on the server copy as surveyed, not the common record:
                // `push_selection` already applied the record's rule, including `no_history`.
                batch.guard(&survey.remote);
                let accepted = batch.contents();
                let written = batch.written();
                let already = ledger::synced_files(state);
                let fresh = fresh_claims(&written, |name| {
                    already.iter().any(|row| row.as_slice() == name.as_bytes())
                });
                // Claimed before the exchange; the unconfirmed record is written first so
                // a failed write never leaves a claim without it.
                let sends = unconfirmed_sends(&fresh, &survey.common, &accepted);
                survey.common.record_unconfirmed(sends.clone())?;
                ledger::store(state, &fp.anchor, &written, &[], &[]);
                let sent = channel_send(project, ssh, channel, batch);
                // A lost exchange may have applied the replaces (`attempted`); rsync or
                // the error follows the record.
                if matches!(sent, Ok(Sent::Lost) | Err(_)) {
                    let replaced = attempted(&survey.common, &accepted)
                        .into_iter()
                        .filter(|(p, _)| !sends.contains_key(p))
                        .collect();
                    survey.common.record_unconfirmed(replaced)?;
                }
                match sent? {
                    Sent::Applied(applied) => streamed = Some((applied, accepted)),
                    Sent::Refused(refused) => {
                        let (rest, kept_back) = split_refusal(&for_rsync, &refused);
                        let retire: Vec<String> = kept_back
                            .iter()
                            .map(|(p, _)| p.clone())
                            .filter(|p| fresh.contains(p))
                            .collect();
                        ledger::store(state, &fp.anchor, &[], &retire, &[]);
                        survey.common.settle(&retire)?;
                        for (p, reason) in &kept_back {
                            ui::warn(&format!(
                                "sync conflict: {p} — the server's copy of it {reason} since the survey; both copies are preserved and the next sync decides again"
                            ));
                            held.push(p.clone());
                            survey.conflicts.insert(p.clone());
                        }
                        for_rsync = rest;
                    }
                    Sent::Unavailable | Sent::Lost => {
                        // A dead channel must not downgrade `--keep-local` to unguarded rsync.
                        if !survey.overwrite.is_empty() {
                            for_rsync.retain(|p| {
                                if survey.overwrite.contains_key(p) {
                                    ui::warn(&format!(
                                        "{p}: could not send over the persistent channel; both copies are preserved"
                                    ));
                                    held.push(p.clone());
                                    survey.conflicts.insert(p.clone());
                                    false
                                } else {
                                    true
                                }
                            });
                        }
                    }
                }
            }
        }
        match streamed {
            Some((applied, accepted)) => {
                survey.common.record(accepted.clone())?;
                survey.remote.extend(accepted);
                confirmed = true;
                Pass {
                    events: applied.changed.into_iter().map(Event::Push).collect(),
                    failed: None,
                }
            }
            None => {
                let mut names: Vec<Vec<u8>> =
                    for_rsync.iter().map(|p| p.as_bytes().to_vec()).collect();
                names.extend(dirs.into_iter().map(String::into_bytes));
                rsync_pass_dir(
                    rsync_bin,
                    project,
                    fp,
                    ssh,
                    &survey.plan.excludes,
                    &[],
                    &["--checksum"],
                    Direction::Up,
                    Some(&names),
                    deadline,
                )?
            }
        }
    };
    // Claimed before the failure is raised: rsync exit 23 still put files on the server.
    let kept: Vec<_> = survey
        .plan
        .kept
        .iter()
        .filter(|p| !held.iter().any(|h| h.as_bytes() == p.as_slice()))
        .cloned()
        .collect();
    let claimed = claim(&kept, &survey.plan.kept_dirs, &pass.events);
    ledger::store(state, &fp.anchor, &claimed, &[], &[]);
    // The pre-exchange claim does not end a return: a refusal retires that claim again.
    survey.common.end_return(&claimed)?;
    let events = pass.or_fail()?;
    if !confirmed {
        survey.confirm(ssh, project, fp, &event_paths(&events), deadline)?;
    }
    Ok(events)
}

// No record means the claim stands; a copy among ulak's unconfirmed sends is not a server
// change either.
fn moved_on_the_server(
    common: Option<&String>,
    sent: Option<&std::collections::BTreeSet<String>>,
    remote: Option<&String>,
) -> bool {
    matches!((common, remote), (Some(c), Some(r)) if c != r && !sent.is_some_and(|s| s.contains(r)))
}

pub(crate) fn split_moved(
    doomed: Vec<String>,
    common: &crate::baseline::State,
    remote: &crate::baseline::Contents,
) -> (Vec<String>, Vec<String>) {
    doomed.into_iter().partition(|p| {
        !moved_on_the_server(
            common.get(p),
            common.unconfirmed(p),
            remote.get(p).and_then(Option::as_ref),
        )
    })
}

// Each row is marked returning before its claim is retired.
fn retire_moved(
    state: &crate::config::WorkspaceStateKey,
    anchor: &std::path::Path,
    common: &mut crate::baseline::State,
    remote: &crate::baseline::Contents,
    doomed: Vec<String>,
) -> Result<Vec<String>> {
    let (doomed, moved) = split_moved(doomed, common, remote);
    if !moved.is_empty() {
        common.mark_returning(&moved)?;
        ledger::store(state, anchor, &[], &moved, &[]);
        common.settle(&moved)?;
        for p in &moved {
            ui::warn(&format!(
                "{p} changed on the server after it was last synced, so your deletion was not applied; the server's copy comes back"
            ));
        }
    }
    Ok(doomed)
}

fn landed_back(common: &crate::baseline::State, created: &[Event]) -> Vec<String> {
    created
        .iter()
        .filter_map(|e| match e {
            Event::Push(p) if common.returning(p) => Some(p.clone()),
            _ => None,
        })
        .collect()
}

fn returns_the_server_lost(
    marked: &std::collections::BTreeSet<String>,
    unclaimed: &[Vec<u8>],
    claimed: &[Vec<u8>],
    excluded: &crate::selection::Excludes,
    (roots, pruned): &(
        std::collections::BTreeSet<String>,
        std::collections::BTreeSet<String>,
    ),
    anchor: &std::path::Path,
) -> Vec<String> {
    let listed_under = |root: &str, name: &str| {
        root == "." || walk::protect_covers(root.strip_prefix("./").unwrap_or(root), name)
    };
    marked
        .iter()
        .filter(|name| {
            let raw = name.as_bytes();
            roots.iter().any(|root| listed_under(root, name))
                && !pruned.iter().any(|p| walk::protect_covers(p, name))
                && !excluded.contains(raw)
                && !unclaimed.iter().any(|u| u == raw)
                && !claimed.iter().any(|c| c == raw)
                && std::fs::symlink_metadata(anchor.join(name))
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        })
        .cloned()
        .collect()
}

// Claim before ending the return: an interruption then leaves a mark on a claimed name,
// not an unclaimed file.
fn claim_returned(
    state: &crate::config::WorkspaceStateKey,
    anchor: &std::path::Path,
    common: &mut crate::baseline::State,
    landed: &[String],
) -> Result<()> {
    if landed.is_empty() {
        return Ok(());
    }
    let rows: Vec<Vec<u8>> = landed.iter().map(|p| p.as_bytes().to_vec()).collect();
    ledger::store(state, anchor, &rows, &[], &[]);
    common.end_return(landed)
}

fn forget_removed(common: &mut crate::baseline::State, removed: &[String]) -> Result<()> {
    let gone = removed
        .iter()
        .filter(|p| {
            common.get(p).is_some() || common.unconfirmed(p).is_some() || common.returning(p)
        })
        .map(|p| (p.clone(), None))
        .collect();
    common.record(gone)
}

fn never_landed(
    common: Option<&String>,
    sent: Option<&std::collections::BTreeSet<String>>,
    remote: Option<&String>,
) -> bool {
    common.is_none() && matches!((sent, remote), (Some(s), Some(r)) if !s.contains(r))
}

// Includes still-unconfirmed earlier sends: a retry whose receipt is lost again may be the
// copy that arrived.
fn unconfirmed_sends(
    fresh: &[String],
    common: &crate::baseline::State,
    accepted: &crate::baseline::Contents,
) -> std::collections::BTreeMap<String, String> {
    accepted
        .iter()
        .filter(|(p, _)| fresh.contains(p) || common.unconfirmed(p).is_some())
        .filter_map(|(p, c)| Some((p.clone(), c.clone()?)))
        .collect()
}

// Only names with agreed content: recording a lost replace of any other claim makes
// `never_landed` bring a deleted file back.
fn attempted(
    common: &crate::baseline::State,
    accepted: &crate::baseline::Contents,
) -> std::collections::BTreeMap<String, String> {
    accepted
        .iter()
        .filter(|(p, _)| common.get(p).is_some())
        .filter_map(|(p, c)| Some((p.clone(), c.clone()?)))
        .collect()
}

pub(crate) fn split_never_landed(
    doomed: Vec<String>,
    common: &crate::baseline::State,
    remote: &crate::baseline::Contents,
) -> (Vec<String>, Vec<String>) {
    doomed.into_iter().partition(|p| {
        never_landed(
            common.get(p),
            common.unconfirmed(p),
            remote.get(p).and_then(Option::as_ref),
        )
    })
}

fn retire_never_landed(
    state: &crate::config::WorkspaceStateKey,
    anchor: &std::path::Path,
    common: &mut crate::baseline::State,
    remote: &crate::baseline::Contents,
    doomed: Vec<String>,
) -> Result<Vec<String>> {
    let (foreign, doomed) = split_never_landed(doomed, common, remote);
    if !foreign.is_empty() {
        ledger::store(state, anchor, &[], &foreign, &[]);
        common.settle(&foreign)?;
        common.end_return(&foreign)?;
        for p in &foreign {
            ui::dim(&format!(
                "{p} stays on the server: ulak's own send of it never landed there"
            ));
        }
    }
    Ok(doomed)
}

pub(crate) fn sent_without_history<'a>(
    names: impl IntoIterator<Item = &'a String>,
    base: &crate::baseline::Contents,
    local: &crate::baseline::Contents,
    remote: &crate::baseline::Contents,
) -> Vec<&'a String> {
    names
        .into_iter()
        .filter(|p| {
            base.get(*p).and_then(Option::as_ref).is_none()
                && local.get(*p).is_some_and(Option::is_some)
                && remote.get(*p).is_some_and(Option::is_some)
                && remote.get(*p) != local.get(*p)
        })
        .collect()
}

fn say_what_no_history_sends<'a>(
    names: impl IntoIterator<Item = &'a String>,
    base: &crate::baseline::Contents,
    local: &crate::baseline::Contents,
    remote: &crate::baseline::Contents,
) {
    for p in sent_without_history(names, base, local, remote) {
        ui::warn(&format!(
            "sync: {p} — no shared history; the local copy is sent over the server's (set [sync] no_history = \"hold\" to keep both instead)"
        ));
    }
}

fn content_conflict(detail: &str) -> anyhow::Error {
    fail!("sync preserved differing copies: {detail}")
        .now("compare the local and server files, preserve the desired edits on both sides, then run ulak sync")
        .into_err()
}

fn event_paths(events: &[Event]) -> Vec<Vec<u8>> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Push(p) if !p.ends_with('/') => Some(p.as_bytes().to_vec()),
            _ => None,
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn remember_common(
    common: &mut crate::baseline::State,
    ssh: &Ssh,
    project: &Project,
    fp: &Footprint,
    names: &[Vec<u8>],
    deadline: &crate::proc::Budget,
) -> Result<()> {
    let remote = crate::baseline::remote(ssh, &project.remote_dir(), names, deadline)?;
    let local = crate::baseline::local(&fp.anchor, names)?;
    common.record(crate::baseline::equal(&local, &remote))
}

// rsync rescans after the walk, so files created in between travel; claim what it sent.
// Directories come only from the walk: itemize rows name only what changed.
fn claim(kept: &[Vec<u8>], kept_dirs: &[Vec<u8>], events: &[Event]) -> Vec<Vec<u8>> {
    let mut all = kept.to_vec();
    all.extend(events.iter().filter_map(|e| match e {
        Event::Push(p) if !p.ends_with('/') => Some(p.clone().into_bytes()),
        _ => None,
    }));
    all.extend(kept_dirs.iter().map(|d| ledger::dir_row(d)));
    all.sort();
    all.dedup();
    all
}

#[allow(clippy::too_many_arguments)]
fn pull(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    quiet: bool,
    survey: &mut Survey,
    deadline: &crate::proc::Budget,
    since: Option<std::time::SystemTime>,
    channel: &mut Option<crate::stream::Client>,
) -> Result<SyncReport> {
    let rsync_bin = local_rsync()?;
    let state = project.state_key(&ssh.dest);
    let mut held_back: Vec<String> = since
        .map(|since| touched_since(&fp.anchor, &survey.plan.kept, since))
        .unwrap_or_default()
        .iter()
        .map(|rel| hold_at_the_highest_gap(&fp.anchor, rel))
        .collect();
    let (held, selected) = pull_selection(&survey.common.entries, &survey.local, &survey.remote);
    held_back.extend(held);
    survey
        .common
        .record(crate::baseline::equal(&survey.local, &survey.remote))?;
    held_back.sort();
    held_back.dedup();

    // `--existing` creates nothing, so this pass cannot undo a deletion whenever it lands.
    let refresh = ["--checksum", "--update", "--existing", "--prune-empty-dirs"];
    let excluded = crate::selection::Excludes::new(
        survey
            .plan
            .excludes
            .iter()
            .cloned()
            .chain(held_back.iter().map(|p| p.as_bytes().to_vec())),
    );
    let names: Vec<Vec<u8>> = selected.iter().map(|p| p.as_bytes().to_vec()).collect();
    let readable: Vec<&Vec<u8>> = names.iter().filter(|n| !excluded.contains(n)).collect();
    let mut streamed = None;
    if !readable.is_empty() && readable.len() <= 64 {
        let mut batch = crate::stream::Batch::new();
        if readable
            .iter()
            .all(|n| String::from_utf8(n.to_vec()).is_ok_and(|n| batch.read(n).is_some()))
            && let Sent::Applied(applied) = channel_send(project, ssh, channel, batch)?
        {
            let mut landed = Vec::new();
            let mut agreed = crate::baseline::Contents::new();
            for pulled in &applied.pulled {
                let Some(expected) = survey.cache.stamp_of(&pulled.path) else {
                    continue;
                };
                if crate::stream::land(&fp.anchor, pulled, Some(expected))?.is_some() {
                    landed.push(Event::Push(pulled.path.clone()));
                    agreed.insert(pulled.path.clone(), Some(pulled.content.clone()));
                }
            }
            survey.common.record(agreed.clone())?;
            survey.local.extend(agreed.clone());
            survey.remote.extend(agreed);
            streamed = Some(landed);
        }
    }
    let refreshed_by_rsync = streamed.is_none();
    let mut events = match streamed {
        Some(landed) => landed,
        None => rsync_pass_dir(
            &rsync_bin,
            project,
            fp,
            ssh,
            &survey.plan.excludes,
            &held_back,
            &refresh,
            Direction::Down,
            (selected.len() <= EXACT_PASS_LIMIT).then_some(names.as_slice()),
            deadline,
        )?
        .or_fail()?,
    };
    // `--ignore-existing` still checks the receiving path at transfer time.
    let (listing, marked) = match survey.listing.take() {
        Some(listing) => (listing, std::mem::take(&mut survey.returning_when_listed)),
        None => {
            let marked = survey.common.returning_names();
            let listing = remote_files(project, fp, ssh, &survey.plan.excludes, deadline)?;
            (listing, marked)
        }
    };
    let claimed = ledger::synced_files(&state);
    let unclaimed = crate::selection::unclaimed(&listing, &claimed, &excluded)?;
    if !marked.is_empty() {
        let lost = returns_the_server_lost(
            &marked,
            &unclaimed,
            &claimed,
            &excluded,
            &inventory_scope(&project.sync_rules().protect, fp, &survey.plan.excludes),
            &fp.anchor,
        );
        survey.common.end_return(&lost)?;
    }
    let mut created = None;
    if !unclaimed.is_empty() && unclaimed.len() <= 64 {
        let mut batch = crate::stream::Batch::new();
        if unclaimed
            .iter()
            .all(|n| String::from_utf8(n.clone()).is_ok_and(|n| batch.read(n).is_some()))
            && let Sent::Applied(applied) = channel_send(project, ssh, channel, batch)?
        {
            let mut landed = Vec::new();
            let mut agreed = crate::baseline::Contents::new();
            for pulled in &applied.pulled {
                if crate::stream::land(&fp.anchor, pulled, None)?.is_some() {
                    landed.push(Event::Push(pulled.path.clone()));
                    agreed.insert(pulled.path.clone(), Some(pulled.content.clone()));
                }
            }
            survey.common.record(agreed.clone())?;
            survey.local.extend(agreed.clone());
            survey.remote.extend(agreed);
            created = Some(landed);
        }
    }
    let created_by_rsync = created.is_none();
    let invented = match created {
        Some(landed) => landed,
        None => rsync_pass_dir(
            &rsync_bin,
            project,
            fp,
            ssh,
            &survey.plan.excludes,
            &held_back,
            &["--ignore-existing", "--prune-empty-dirs"],
            Direction::Down,
            Some(&unclaimed),
            deadline,
        )?
        .or_fail()?,
    };
    say_what_slipped_past_the_ignores(project, fp, &invented);
    let mut confirm = Vec::new();
    if created_by_rsync {
        confirm.extend(event_paths(&invented));
    }
    if refreshed_by_rsync {
        confirm.extend(event_paths(&events));
    }
    let landed = landed_back(&survey.common, &invented);
    events.extend(invented);
    survey.confirm(ssh, project, fp, &confirm, deadline)?;
    // Claimed only now, beside the content just recorded for them.
    claim_returned(&state, &fp.anchor, &mut survey.common, &landed)?;

    let mut report = SyncReport::default();
    for e in &events {
        if let Event::Push(p) = e
            && !p.ends_with('/')
        {
            report.pulled += 1;
            if !quiet {
                ui::dim(&format!("↓ {p}"));
            }
        }
    }
    if report.pulled > 0 && !quiet {
        ui::dim(&format!(
            "{} file(s) the stack produced came back from the server",
            report.pulled
        ));
    }
    Ok(report)
}

pub fn pull_back(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    quiet: bool,
    deadline: &crate::proc::Budget,
    since: Option<std::time::SystemTime>,
) -> Result<SyncReport> {
    let plan = checked_plan(project, fp)?;
    let mut survey = Survey::take(project, fp, ssh, plan, true, deadline)?;
    let report = pull(
        project,
        fp,
        ssh,
        quiet,
        &mut survey,
        deadline,
        since,
        &mut None,
    )?;
    survey.finish()?;
    Ok(report)
}

fn say_what_slipped_past_the_ignores(project: &Project, fp: &Footprint, invented: &[Event]) {
    let slipped = slipped_past_the_ignores(&project.sync_rules(), fp, invented);
    if slipped.is_empty() {
        return;
    }
    let written: Vec<String> = slipped
        .iter()
        .map(|p| walk::as_written(&project.inv.project_dir, &fp.anchor, p))
        .collect();
    ui::warn(&format!(
        "the stack made {} on the server and it came home, though this project's ignore rules cover it — nothing here could exclude a path that did not exist yet",
        written.join(", ")
    ));
    ui::dim("    to keep it on the server from now on: add it to [sync] protect in ulak.toml");
}

fn slipped_past_the_ignores(
    cfg: &crate::config::SyncCfg,
    fp: &Footprint,
    invented: &[Event],
) -> Vec<String> {
    if invented.is_empty() {
        return Vec::new();
    }
    let build = fp.build_filter();
    let mut slipped: Vec<String> = invented
        .iter()
        .filter_map(|e| match e {
            Event::Push(p) => Some(p.as_str()),
            Event::Delete(_) => None,
        })
        .map(|p| p.trim_end_matches('/'))
        .filter(|p| walk::is_ignored(&fp.anchor, &fp.anchor.join(p), cfg, &build).unwrap_or(false))
        .map(str::to_string)
        .collect();
    slipped.sort();
    slipped.dedup();
    let outermost = slipped.clone();
    slipped.retain(|p| {
        !outermost
            .iter()
            .any(|o| o != p && p.starts_with(&format!("{o}/")))
    });
    slipped
}

// rsync mtimes are whole seconds, so a same-second save cannot be ordered against the
// server's copy; the tie goes to the local file.
fn touched_since(
    anchor: &std::path::Path,
    kept: &[Vec<u8>],
    since: std::time::SystemTime,
) -> Vec<String> {
    let cutoff = since
        .checked_sub(std::time::Duration::from_secs(1))
        .unwrap_or(since);
    kept.iter()
        .filter_map(|rel| std::str::from_utf8(rel).ok())
        .filter(|rel| {
            std::fs::symlink_metadata(anchor.join(rel))
                .and_then(|m| m.modified())
                .is_ok_and(|m| m >= cutoff)
        })
        .map(str::to_string)
        .collect()
}

// Held at the highest missing ancestor: excluding only the file lets `+ dir/***` create
// an empty parent here, which is then pushed back.
fn hold_at_the_highest_gap(anchor: &std::path::Path, rel: &str) -> String {
    let mut held = rel.to_string();
    let mut cursor = std::path::Path::new(rel);
    while let Some(parent) = cursor.parent() {
        if parent.as_os_str().is_empty() || anchor.join(parent).exists() {
            break;
        }
        // The trailing slash is what makes rsync refuse to descend.
        held = format!("{}/", parent.display());
        cursor = parent;
    }
    held
}

// Files first, then `rmdir -p`, never `rm -r`: a directory the container filled must stay.
// Rows the script could not remove stay claimed.
fn delete_remote(
    ssh: &Ssh,
    project: &Project,
    doomed: &[String],
    doomed_dirs: &[String],
) -> Result<Removal> {
    let script = removal_script(&project.remote_dir(), doomed, doomed_dirs);
    let out = ssh.run_checked(&script, "removing what you deleted")?;
    Ok(parse_removal(
        &String::from_utf8_lossy(&out.stdout),
        doomed,
        doomed_dirs,
    ))
}

// Takes the workspace lock itself (doctor holds none); a caller holding it too deadlocks.
pub fn push_no_delete(project: &Project, fp: &Footprint, ssh: &Ssh) -> Result<(SyncReport, bool)> {
    let rsync_bin = local_rsync()?;
    let plan = checked_plan(project, fp)?;
    let id = project.workspace_id();
    let state = project.state_key(&ssh.dest);
    let _lock = crate::lockfile::WorkspaceLock::acquire(id)?;
    on_layout(
        ensure_workspace(ssh, project)?,
        &state,
        &mut Vec::new(),
        &mut Vec::new(),
    );
    let deadline = crate::proc::Budget::new(crate::proc::RECONCILE);
    let mut survey = Survey::take(project, fp, ssh, plan, false, &deadline)?;
    let events = push_and_claim(
        &rsync_bin,
        project,
        fp,
        ssh,
        &mut survey,
        &state,
        &deadline,
        &mut None,
    )?;
    survey.finish()?;
    let pending = !doomed_files(project, &state, &fp.anchor, &survey.plan.kept).is_empty();
    let mut report = render_events(&events, true);
    report.conflicts = survey.conflicts.iter().cloned().collect();
    Ok((report, pending))
}

fn checked_plan(project: &Project, fp: &Footprint) -> Result<walk::WalkReport> {
    let mut plan = walk::WalkReport::default();
    let rules = project.sync_rules();
    let build = fp.build_filter();
    for dir in fp.sync_dirs() {
        let part = walk::plan_in(&fp.anchor, &dir, &rules, &build)?;
        plan.excludes.extend(part.excludes);
        plan.bad_names.extend(part.bad_names);
        plan.kept.extend(part.kept);
        plan.kept_dirs.extend(part.kept_dirs);
    }
    // Individually-named files have their own filter rule and no walk; claim them here.
    let excluded = crate::selection::Excludes::new(plan.excludes.iter().cloned());
    for e in &fp.entries {
        if e.is_dir || !e.exists {
            continue;
        }
        if let Some(rel) = crate::invocation::anchor_rel(&fp.anchor, &e.local) {
            // Never a protected one: this loop is the only door to a claim on server-owned data.
            if crate::walk::protected(&rules.protect, &rel) {
                continue;
            }
            // Nor one an exclude keeps local: rsync and the pull's inventory never carry it.
            if excluded.contains(rel.as_bytes()) {
                continue;
            }
            plan.kept.push(rel.into_bytes());
        }
    }
    plan.kept.sort();
    plan.kept.dedup();
    plan.kept_dirs.sort();
    plan.kept_dirs.dedup();
    refuse_bad_names(&plan)?;
    Ok(plan)
}

fn refuse_bad_names(plan: &walk::WalkReport) -> Result<()> {
    if plan.bad_names.is_empty() {
        return Ok(());
    }
    let sample = plan.bad_names.iter().take(5).cloned().collect::<Vec<_>>();
    Err(fail!(
        "{} file name(s) cannot be synced safely (newlines or non-UTF8 bytes in the name): {}",
        plan.bad_names.len(),
        sample.join(", ")
    )
    .now("rename those files, or add them to [sync] exclude in ulak.toml")
    .into_err())
}

fn rescanned_plan(
    cfg: &crate::config::SyncCfg,
    fp: &Footprint,
    previous: &walk::WalkReport,
    paths: &std::collections::BTreeSet<PathBuf>,
) -> Result<Option<(walk::WalkReport, Vec<PathBuf>)>> {
    let sync_dirs = fp.sync_dirs();
    let build = fp.build_filter();
    let excluded = crate::selection::Excludes::new(previous.excludes.iter().cloned());
    let known = |dir: &std::path::Path| {
        sync_dirs.iter().any(|d| d == dir)
            || crate::invocation::anchor_rel(&fp.anchor, dir)
                .is_some_and(|rel| previous.kept_dirs.contains(&rel.into_bytes()))
    };
    let mut scopes = std::collections::BTreeSet::new();
    for path in paths {
        let scope = if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) && known(path) {
            path.as_path()
        } else {
            let mut parent = path.parent();
            while let Some(dir) = parent
                && !dir.is_dir()
            {
                parent = dir.parent();
            }
            let Some(parent) = parent.filter(|p| p.starts_with(&fp.anchor)) else {
                return Ok(None);
            };
            parent
        };
        if !sync_dirs.iter().any(|d| scope.starts_with(d)) {
            continue;
        }
        let Some(rel) = crate::invocation::anchor_rel(&fp.anchor, scope) else {
            return Ok(None);
        };
        if rel != "." && excluded.contains(rel.as_bytes()) {
            continue;
        }
        if !known(scope) && walk::is_ignored(&fp.anchor, scope, cfg, &build)? {
            continue;
        }
        scopes.insert(scope.to_path_buf());
    }
    let scopes: Vec<PathBuf> = scopes
        .iter()
        .filter(|s| !scopes.iter().any(|o| o != *s && s.starts_with(o)))
        .cloned()
        .collect();
    let within = |raw: &Vec<u8>| {
        std::str::from_utf8(raw).is_ok_and(|r| {
            let p = fp.anchor.join(r);
            scopes.iter().any(|s| p.starts_with(s))
        })
    };
    let mut plan = walk::WalkReport {
        excludes: previous
            .excludes
            .iter()
            .filter(|r| !within(r))
            .cloned()
            .collect(),
        bad_names: Vec::new(),
        kept: previous
            .kept
            .iter()
            .filter(|r| !within(r))
            .cloned()
            .collect(),
        kept_dirs: previous
            .kept_dirs
            .iter()
            .filter(|r| !within(r))
            .cloned()
            .collect(),
    };
    for scope in &scopes {
        let part = walk::plan_in(&fp.anchor, scope, cfg, &build)?;
        plan.excludes.extend(part.excludes);
        plan.bad_names.extend(part.bad_names);
        plan.kept.extend(part.kept);
        plan.kept_dirs.extend(part.kept_dirs);
        if let Some(rel) = crate::invocation::anchor_rel(&fp.anchor, scope)
            && previous.kept_dirs.contains(&rel.as_bytes().to_vec())
        {
            plan.kept_dirs.push(rel.into_bytes());
        }
    }
    plan.kept.sort();
    plan.kept.dedup();
    plan.kept_dirs.sort();
    plan.kept_dirs.dedup();
    plan.excludes.sort();
    plan.excludes.dedup();
    refuse_bad_names(&plan)?;
    Ok(Some((plan, scopes)))
}

fn confirm_deletions(doomed: &[String], budget: crate::config::DeleteBudget) -> Result<bool> {
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Ok(false);
    }
    ui::warn(&format!(
        "this sync wants to delete {} files on the server (budget: {budget})",
        doomed.len()
    ));
    for p in doomed.iter().take(20) {
        ui::dim(&format!("- {p}"));
    }
    if doomed.len() > 20 {
        ui::dim(&format!("… and {} more", doomed.len() - 20));
    }
    match inquire::Confirm::new("delete these files on the server?")
        .with_default(false)
        .prompt()
    {
        Ok(answer) => Ok(answer),
        Err(
            inquire::InquireError::OperationCanceled | inquire::InquireError::OperationInterrupted,
        ) => Ok(false),
        Err(e) => Err(e).context("confirmation prompt failed"),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Direction {
    Up,
    Down,
}

#[allow(clippy::too_many_arguments)]
fn rsync_pass(
    rsync_bin: &PathBuf,
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    excludes: &[Vec<u8>],
    held_back: &[String],
    extra: &[&str],
    deadline: &crate::proc::Budget,
) -> Result<Pass> {
    rsync_pass_dir(
        rsync_bin,
        project,
        fp,
        ssh,
        excludes,
        held_back,
        extra,
        Direction::Up,
        None,
        deadline,
    )
}

// rsync takes the FIRST matching rule, so this order is the design.
fn filter_args(protect: &[String], held_back: &[String], footprint: Vec<String>) -> Vec<String> {
    // rsync appends its own partial-dir exclude last, after `+ dir/***` has won: rank it first.
    let mut args = vec!["--filter=- .ulak-partial/".to_string()];
    for t in held_back {
        args.push(format!("--filter=- {}", walk::rsync_filter_pattern(t)));
    }
    for p in protect.iter().filter_map(|p| walk::protect_entry(p)) {
        let p = p.as_str();
        // Escaped: a literal `[` or `*` must not become a glob and void the protection.
        let pattern = walk::rsync_filter_pattern(p);
        args.push(format!("--filter=P {pattern}"));
        args.push(format!("--filter=- {pattern}"));
    }
    // The ignores arrive on stdin, so this flag's position is their rank.
    args.push("--exclude-from=-".to_string());
    args.extend(footprint.into_iter().map(|r| format!("--filter={r}")));
    args
}

#[allow(clippy::too_many_arguments)]
fn rsync_pass_dir(
    rsync_bin: &PathBuf,
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    excludes: &[Vec<u8>],
    held_back: &[String],
    extra: &[&str],
    dir: Direction,
    selected: Option<&[Vec<u8>]>,
    deadline: &crate::proc::Budget,
) -> Result<Pass> {
    let mut cmd = Command::new(rsync_bin);
    cmd.args([
        "--recursive",
        "--links",
        "--perms",
        "--times",
        "--compress",
        "--delay-updates",
        "--partial-dir=.ulak-partial",
        "--itemize-changes",
        "--from0",
        // NOT --contimeout: it governs only rsync:// daemons, never an ssh transport.
        "--timeout=60",
    ]);
    let excluded = crate::selection::Excludes::new(
        excludes
            .iter()
            .cloned()
            .chain(held_back.iter().map(|p| p.as_bytes().to_vec())),
    );
    let selected = selected.map(|paths| {
        paths
            .iter()
            .filter(|p| !excluded.contains(p))
            .collect::<Vec<_>>()
    });
    if selected.as_ref().is_some_and(Vec::is_empty) {
        return Ok(Pass {
            events: Vec::new(),
            failed: None,
        });
    }
    let mut filters = filter_args(
        &project.sync_rules().protect,
        if selected.is_some() { &[] } else { held_back },
        fp.filter_rules(),
    );
    if selected.is_some() {
        // Exact leaves only: recursing a selected directory reopens children the walker refused.
        cmd.args(["--no-recursive", "--files-from=-", "--ignore-missing-args"]);
        filters.retain(|arg| arg != "--exclude-from=-");
    }
    cmd.args(filters);
    cmd.args(extra);
    cmd.arg("-e").arg(ssh.rsync_transport());
    let local = format!("{}/", fp.anchor.display());
    let remote = format!("{}:{}/", ssh.dest, project.remote_dir());
    cmd.arg("--");
    match dir {
        Direction::Up => cmd.arg(&local).arg(&remote),
        Direction::Down => cmd.arg(&remote).arg(&local),
    };
    let payload: Vec<u8> = match selected {
        Some(paths) => paths
            .iter()
            .flat_map(|p| p.iter().copied().chain([0]))
            .collect(),
        None => excludes
            .iter()
            .flat_map(|e| {
                let mut v = walk::rsync_exclude_pattern(e);
                v.push(0);
                v
            })
            .collect(),
    };
    let out = crate::proc::run_bounded(&mut cmd, Some(payload), deadline.remaining())?;
    crate::audit::record_command("rsync", &cmd, out.status.code());
    if out.timed_out {
        let sync = crate::management::root_command(project, &["sync"]);
        return Err(fail!(
            "the sync to {} ran past its {}-minute budget and was stopped",
            ssh.dest,
            crate::proc::RECONCILE.as_secs() / 60
        )
        .now(format!(
            "check the link: ssh -o ConnectTimeout=10 {} true",
            ssh.dest
        ))
        .now(format!(
            "nothing was deleted; rerun when the connection is back: {sync}"
        ))
        .into_err());
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let events = parse_itemized(&stdout);

    // rsync exit 23 (partial transfer) still moved bytes: the claiming caller needs the rows.
    let failed = match out.status.code() {
        Some(0) => None,
        // 24: files vanished mid-transfer (normal while editing)
        Some(24) => {
            ui::warn(
                "some files vanished while syncing (edited mid-flight) — resync will catch up",
            );
            None
        }
        code => {
            let sync = crate::management::root_command(project, &["sync"]);
            let doctor = crate::management::root_command(project, &["doctor"]);
            Some(map_rsync_failure(
                code,
                &String::from_utf8_lossy(&out.stderr),
                ssh,
                &sync,
                &doctor,
            ))
        }
    };
    Ok(Pass { events, failed })
}

// `--checksum`, not `--ignore-times`, which itemizes every offered path as sent.
fn offer_again(
    rsync_bin: &PathBuf,
    project: &Project,
    ssh: &Ssh,
    fp: &Footprint,
    paths: &[String],
    deadline: &crate::proc::Budget,
) -> Result<Pass> {
    let mut cmd = Command::new(rsync_bin);
    cmd.args([
        "--links",
        "--perms",
        "--times",
        "--compress",
        "--delay-updates",
        "--partial-dir=.ulak-partial",
        "--itemize-changes",
        "--from0",
        "--timeout=60",
        "--checksum",
        "--files-from=-",
    ]);
    cmd.arg("-e").arg(ssh.rsync_transport());
    cmd.arg("--");
    cmd.arg(format!("{}/", fp.anchor.display()));
    cmd.arg(format!("{}:{}/", ssh.dest, project.remote_dir()));
    let payload: Vec<u8> = paths
        .iter()
        .flat_map(|p| {
            let mut v = p.clone().into_bytes();
            v.push(0);
            v
        })
        .collect();
    let out = crate::proc::run_bounded(&mut cmd, Some(payload), deadline.remaining())?;
    crate::audit::record_command("rsync", &cmd, out.status.code());
    if out.timed_out {
        let sync = crate::management::root_command(project, &["sync"]);
        return Err(fail!(
            "the sync to {} ran past its {}-minute budget and was stopped",
            ssh.dest,
            crate::proc::RECONCILE.as_secs() / 60
        )
        .now(format!(
            "nothing was deleted; rerun when the connection is back: {sync}"
        ))
        .into_err());
    }
    let events = parse_itemized(&String::from_utf8_lossy(&out.stdout));
    let failed = match out.status.code() {
        // 24: the file vanished between list and transfer, so nothing is owed.
        Some(0) | Some(24) => None,
        code => {
            let sync = crate::management::root_command(project, &["sync"]);
            let doctor = crate::management::root_command(project, &["doctor"]);
            Some(map_rsync_failure(
                code,
                &String::from_utf8_lossy(&out.stderr),
                ssh,
                &sync,
                &doctor,
            ))
        }
    };
    Ok(Pass { events, failed })
}

struct Pass {
    events: Vec<Event>,
    failed: Option<anyhow::Error>,
}

impl Pass {
    fn or_fail(self) -> Result<Vec<Event>> {
        match self.failed {
            Some(e) => Err(e),
            None => Ok(self.events),
        }
    }
}

fn render_events(events: &[Event], quiet: bool) -> SyncReport {
    let mut report = SyncReport::default();
    for e in events {
        match e {
            Event::Push(p) => {
                report.pushed += 1;
                if !quiet {
                    ui::dim(&format!("+ {p}"));
                }
            }
            Event::Delete(p) => {
                report.deleted += 1;
                if !quiet {
                    ui::dim(&format!("- {p}"));
                }
            }
        }
    }
    report
}

fn summarize(report: &SyncReport, quiet: bool, dry_run: bool, budget: crate::config::DeleteBudget) {
    if quiet {
        return;
    }
    let verb = if dry_run { "would sync" } else { "synced" };
    let mut line = format!(
        "{verb} {} change(s), {} deletion(s)",
        report.pushed, report.deleted
    );
    if report.pulled > 0 {
        line.push_str(&format!(", {} from the server", report.pulled));
    }
    if dry_run && !report.conflicts.is_empty() {
        line.push_str(&format!(", {} held as conflicts", report.conflicts.len()));
    }
    ui::ok(&line);
    if let Some(note) = budget_note(budget) {
        ui::dim(&note);
    }
}

fn budget_note(budget: crate::config::DeleteBudget) -> Option<String> {
    budget
        .is_unlimited()
        .then(|| format!("deletion budget: {}", crate::config::UNLIMITED))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inventory::inventory_script;
    use crate::preview::{DeletionPreview, preview_deletions};
    use crate::removal::tests::run_removal;
    use crate::resolve::resolution;

    #[test]
    fn background_audits_distinguish_acknowledged_saves_from_new_children() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, b"before").unwrap();
        let mut session = Session::default();
        session.observed.insert(
            dir.path().into(),
            crate::selection::Stamp::read(dir.path()).unwrap(),
        );
        session
            .children
            .insert(dir.path().into(), directory_children(dir.path()).unwrap());
        let temporary = dir.path().join("temporary");
        std::fs::write(&temporary, b"after").unwrap();
        std::fs::rename(&temporary, &path).unwrap();
        session
            .observed
            .insert(path.clone(), crate::selection::Stamp::read(&path).unwrap());
        session.audit();
        assert!(session.audit.take().unwrap().join().unwrap().is_empty());
        std::fs::write(dir.path().join("new"), b"born locally").unwrap();
        session.audit();
        assert_eq!(
            session.audit.take().unwrap().join().unwrap(),
            std::collections::BTreeSet::from([dir.path().to_path_buf()])
        );
        std::fs::write(&path, b"not acknowledged").unwrap();
        session.audit();
        assert!(
            session
                .audit
                .take()
                .unwrap()
                .join()
                .unwrap()
                .contains(&path)
        );
    }

    fn inventory_footprint(anchor: &std::path::Path) -> Footprint {
        Footprint {
            anchor: anchor.to_path_buf(),
            entries: Vec::new(),
            server_refs: Vec::new(),
            whole_anchor: true,
            contexts: Vec::new(),
            pinned: Vec::new(),
            model_json: String::new(),
        }
    }

    #[test]
    fn inventory_names_are_relative_and_protected_globs_remain_literal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for (path, bytes) in [
            ("kept/x", "ok"),
            ("data[*]/secret", "secret"),
            ("data1/safe", "yes"),
            (".ulak-partial/blob", "partial"),
        ] {
            let p = root.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        }
        std::os::unix::fs::symlink("kept", root.join("link")).unwrap();
        let fp = inventory_footprint(root);
        let script = inventory_script(root.to_str().unwrap(), &["data[*]".into()], &fp, &[]);
        let mut cmd = Command::new("sh");
        cmd.arg("-s");
        let out =
            crate::proc::run_bounded(&mut cmd, Some(script.into_bytes()), crate::proc::SCRIPT)
                .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let names =
            crate::selection::unclaimed(&out.stdout, &[], &crate::selection::Excludes::new([]))
                .unwrap();
        assert_eq!(
            names,
            [b"data1/safe".to_vec(), b"kept/x".to_vec(), b"link".to_vec()]
        );
    }

    #[test]
    fn warm_selection_detects_same_size_saves_and_rename_over_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("file");
        std::fs::write(&path, b"one").unwrap();
        let original_time = std::fs::metadata(&path).unwrap().modified().unwrap();
        let observed = std::collections::BTreeMap::from([(
            path.clone(),
            crate::selection::Stamp::read(&path).unwrap(),
        )]);
        let paths = std::collections::BTreeSet::from([path.clone()]);
        assert!(
            changed_leaves(
                tmp.path(),
                &Session {
                    observed: observed.clone(),
                    ..Session::default()
                },
                &paths
            )
            .unwrap()
            .is_empty()
        );
        std::fs::write(&path, b"two").unwrap();
        assert_eq!(
            changed_leaves(
                tmp.path(),
                &Session {
                    observed: observed.clone(),
                    ..Session::default()
                },
                &paths
            )
            .unwrap()
            .len(),
            1
        );
        let staged = tmp.path().join("staged");
        std::fs::write(&staged, b"new").unwrap();
        std::fs::File::open(&staged)
            .unwrap()
            .set_modified(original_time)
            .unwrap();
        std::fs::rename(staged, &path).unwrap();
        assert_eq!(
            changed_leaves(
                tmp.path(),
                &Session {
                    observed: observed.clone(),
                    ..Session::default()
                },
                &paths
            )
            .unwrap()
            .len(),
            1
        );
        std::fs::remove_file(&path).unwrap();
        assert!(
            changed_leaves(
                tmp.path(),
                &Session {
                    observed: observed.clone(),
                    ..Session::default()
                },
                &paths
            )
            .is_none()
        );
    }

    #[test]
    fn warm_selection_reconciles_new_paths_and_changed_ignore_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let edit = |name: &str| {
            let path = tmp.path().join(name);
            std::fs::write(&path, b"old").unwrap();
            let observed = std::collections::BTreeMap::from([(
                path.clone(),
                crate::selection::Stamp::read(&path).unwrap(),
            )]);
            std::fs::write(&path, b"new-rule").unwrap();
            changed_leaves(
                tmp.path(),
                &Session {
                    observed,
                    ..Session::default()
                },
                &std::collections::BTreeSet::from([path]),
            )
        };
        for rules in [".dockerignore", "Dockerfile.dockerignore", "ulak.toml"] {
            assert!(
                edit(rules).is_none(),
                "{rules} must send the save to a walk"
            );
        }
        let saved = edit(".gitignore").expect("a .gitignore edit is an ordinary save");
        assert_eq!(
            saved.keys().collect::<Vec<_>>(),
            [&tmp.path().join(".gitignore")]
        );

        let new = tmp.path().join("new");
        std::fs::write(&new, b"new").unwrap();
        assert!(
            changed_leaves(
                tmp.path(),
                &Session::default(),
                &std::collections::BTreeSet::from([new])
            )
            .is_none()
        );
    }

    #[test]
    fn an_atomic_save_selects_the_file_but_a_new_sibling_requires_a_walk() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let file = root.join("file");
        let staging = root.join("temporary");
        std::fs::write(&file, b"before").unwrap();
        let session = Session {
            observed: [root.to_path_buf(), file.clone()]
                .into_iter()
                .map(|p| {
                    let stamp = crate::selection::Stamp::read(&p).unwrap();
                    (p, stamp)
                })
                .collect(),
            children: std::collections::BTreeMap::from([(
                root.to_path_buf(),
                directory_children(root).unwrap(),
            )]),
            owned: std::collections::BTreeSet::from([file.clone()]),
            ..Session::default()
        };
        std::fs::write(&staging, b"after").unwrap();
        std::fs::rename(&staging, &file).unwrap();
        let events =
            std::collections::BTreeSet::from([root.to_path_buf(), file.clone(), staging.clone()]);
        let changed = changed_leaves(root, &session, &events).unwrap();
        assert_eq!(changed.keys().collect::<Vec<_>>(), [&file]);
        assert!(
            changed_leaves(
                root,
                &session,
                &std::collections::BTreeSet::from([root.to_path_buf()])
            )
            .is_none(),
            "a directory-only notification is not proof that its contents are unchanged"
        );
        std::fs::write(&staging, b"a real new file").unwrap();
        assert!(changed_leaves(root, &session, &events).is_none());
        std::fs::remove_file(&file).unwrap();
        assert!(
            changed_leaves(root, &session, &std::collections::BTreeSet::from([file])).is_none()
        );
    }

    #[test]
    fn nothing_reaches_the_ledger_without_the_workspace_lock() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut sources: Vec<(String, String)> = std::fs::read_dir(&src)
            .expect("src/ to be readable")
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "rs"))
            .map(|p| {
                (
                    p.file_name().unwrap().to_string_lossy().into_owned(),
                    std::fs::read_to_string(&p).unwrap_or_default(),
                )
            })
            .collect();
        sources.sort();
        assert!(sources.len() > 20, "src/ went missing: {}", sources.len());

        const DOORS: &[&str] = &[
            "run_sync(",
            "reconcile_once(",
            "reconcile_changes(",
            "pull_back(",
            "ledger::store(",
            "ledger::forget(",
            "invocation::forget_workspace_destination(",
        ];
        let mut checked = 0;
        for (file, text) in &sources {
            if file == "sync.rs" || file == "ledger.rs" {
                continue;
            }
            for door in DOORS {
                for (at, _) in text.match_indices(door) {
                    if in_a_comment(text, at) {
                        continue;
                    }
                    let head = enclosing_fn(text, at);
                    let before = &text[head..at];
                    let locked = before
                        .match_indices("WorkspaceLock::")
                        .filter(|(i, _)| {
                            before[*i..].starts_with("WorkspaceLock::acquire")
                                || before[*i..].starts_with("WorkspaceLock::try_acquire")
                        })
                        // `let _ = WorkspaceLock::acquire(..)` locks nothing.
                        .any(|(i, _)| !line_at(before, i).contains("let _ ="));
                    assert!(
                        locked,
                        "{file}: a `{door}` call reaches the ledger without taking \
                         the workspace lock first"
                    );
                    checked += 1;
                }
            }
        }
        assert!(
            checked >= 10,
            "expected several call sites, found {checked}"
        );

        let mine = include_str!("sync.rs");
        let at = mine
            .find("pub fn push_no_delete(")
            .expect("push_no_delete to still be here");
        let body = &mine[at..at + mine[at..].find("\n}\n").unwrap_or(0)];
        assert!(
            body.contains("WorkspaceLock::acquire"),
            "push_no_delete stopped taking the workspace lock, and doctor holds none"
        );
        for (file, text) in &sources {
            if file == "sync.rs" {
                continue;
            }
            for (at, _) in text.match_indices("push_no_delete(") {
                if in_a_comment(text, at) {
                    continue;
                }
                assert!(
                    !text[enclosing_fn(text, at)..at].contains("WorkspaceLock::"),
                    "{file}: push_no_delete takes the workspace lock itself — holding it \
                     here as well deadlocks the two against each other"
                );
            }
        }
    }

    #[test]
    fn a_push_that_moves_bytes_can_only_be_written_one_way() {
        let mine = include_str!("sync.rs");
        // Spelled at runtime so this test does not match itself.
        let needle = format!("{}(", "rsync_pass");
        let mut checked = 0;
        for (at, _) in mine.match_indices(&needle) {
            if mine[..at].trim_end().ends_with("fn") || in_a_comment(mine, at) {
                continue;
            }
            let args = &mine[at..at + mine[at..].find(")?").unwrap_or(0)];
            if args.contains("--dry-run") {
                continue;
            }
            assert!(
                mine[enclosing_fn(mine, at)..at].contains("fn push_and_claim"),
                "a push outside push_and_claim: whatever it sends lands on the server \
                 with nobody claiming it"
            );
            checked += 1;
        }
        assert_eq!(checked, 1, "expected exactly one way up, found {checked}");
    }

    #[test]
    fn nothing_server_owned_can_be_claimed_by_the_files_named_one_by_one() {
        let mine = include_str!("sync.rs");
        let at = mine
            .find("fn checked_plan")
            .expect("checked_plan is the only door");
        let body = &mine[at..][..mine[at..].find("\n}\n").expect("it ends")];
        let loop_at = body
            .find("for e in &fp.entries")
            .expect("the named-entry loop");
        assert!(
            body[loop_at..].contains("walk::protected"),
            "checked_plan claims individually-named entries without asking whether \
             they are server-owned, and a claimed protect path is one `rm -f` away"
        );
    }

    #[test]
    fn a_push_that_ended_badly_still_claims_what_it_sent() {
        let mine = include_str!("sync.rs");
        let at = mine
            .find("fn push_and_claim")
            .expect("there is one way up and this is its name");
        let body = &mine[at..];
        let body = &body[..body.find("\n}\n").expect("the function ends")];
        let claim = body
            .find("ledger::store")
            .expect("the one way up claims what it sent");
        let raise = body
            .find(".or_fail()")
            .expect("the one way up can still fail");
        assert!(
            claim < raise,
            "push_and_claim raises the rsync failure before it claims, so everything \
             a partial transfer DID put on the server is left unclaimed"
        );
        let at = mine
            .find("fn stream_structure")
            .expect("the channel's way up");
        let body = &mine[at..][..mine[at..].find("\n}\n").expect("it ends")];
        assert!(
            body.find("ledger::store").expect("it claims") < body.find(".send(").expect("it sends"),
            "stream_structure sends before it claims"
        );
    }

    fn enclosing_fn(text: &str, at: usize) -> usize {
        text[..at]
            .match_indices('\n')
            .filter(|(i, _)| {
                let head = text[i + 1..].lines().next().unwrap_or("").trim_start();
                head.starts_with("fn ")
                    || head.starts_with("pub fn ")
                    || head.starts_with("pub(crate) fn ")
                    || head.starts_with("async fn ")
            })
            .map(|(i, _)| i)
            .next_back()
            .unwrap_or(0)
    }

    fn line_at(text: &str, at: usize) -> &str {
        let start = text[..at].rfind('\n').map_or(0, |i| i + 1);
        let end = text[at..].find('\n').map_or(text.len(), |i| at + i);
        &text[start..end]
    }

    fn in_a_comment(text: &str, at: usize) -> bool {
        let line = line_at(text, at).trim_start();
        line.starts_with("//") || line.starts_with("*") || line.starts_with("/*")
    }

    #[test]
    fn what_the_stack_invented_under_an_ignored_path_is_named_when_it_arrives() {
        let temp = tempfile::tempdir().unwrap();
        let anchor = temp.path().canonicalize().unwrap();
        std::fs::write(anchor.join(".gitignore"), "pgdata/\n").unwrap();
        std::fs::create_dir_all(anchor.join("pgdata/base")).unwrap();
        std::fs::write(anchor.join("pgdata/base/1"), "").unwrap();
        std::fs::write(anchor.join("app.log"), "").unwrap();

        let fp = Footprint {
            anchor: anchor.clone(),
            entries: Vec::new(),
            server_refs: Vec::new(),
            whole_anchor: true,
            contexts: Vec::new(),
            pinned: Vec::new(),
            model_json: String::new(),
        };
        let mut cfg = crate::config::SyncCfg {
            exclude: vec!["pgdata/".into()],
            include: Vec::new(),
            protect: Vec::new(),
            max_delete: crate::config::DeleteBudget::Limit(0),
            no_history: crate::config::NoHistory::Send,
        };

        let invented = vec![
            Event::Push("pgdata/".into()),
            Event::Push("pgdata/base/".into()),
            Event::Push("pgdata/base/1".into()),
            Event::Push("app.log".into()),
            Event::Delete("pgdata/old".into()),
        ];
        assert_eq!(
            slipped_past_the_ignores(&cfg, &fp, &invented),
            vec!["pgdata".to_string()],
            "the outermost ignored path is the one worth naming, and a deletion is not \
             something that arrived"
        );

        assert!(slipped_past_the_ignores(&cfg, &fp, &[]).is_empty());
        assert!(
            slipped_past_the_ignores(&cfg, &fp, &[Event::Push("app.log".into())]).is_empty(),
            "a file no rule covers is not a leak"
        );

        cfg.exclude.clear();
        assert!(slipped_past_the_ignores(&cfg, &fp, &invented).is_empty());
    }

    #[test]
    fn the_ledger_claims_what_rsync_sent_not_only_what_the_walk_saw() {
        let walked = vec![b"site/index.html".to_vec()];
        let walked_dirs = vec![b"site".to_vec()];
        let sent = vec![
            Event::Push("site/index.html".into()),
            Event::Push("site/scratch.txt".into()),
            Event::Push("site/".into()),
            Event::Delete("site/old.txt".into()),
        ];
        let claimed = claim(&walked, &walked_dirs, &sent);
        assert_eq!(
            claimed,
            vec![
                b"site/".to_vec(),
                b"site/index.html".to_vec(),
                b"site/scratch.txt".to_vec()
            ],
            "deletions stay out, the new file comes in — and the directory is \
             claimed from the WALK, spelled with the slash that tells it apart"
        );
    }

    #[test]
    fn a_protect_entry_reaches_rsync_anchored_once_however_it_was_spelled() {
        for spelling in ["data", "data/", "./data", "/data", "/data/", "//data"] {
            let args = filter_args(&[spelling.to_string()], &[], vec![]);
            assert!(
                args.contains(&"--filter=P /data".to_string())
                    && args.contains(&"--filter=- /data".to_string()),
                "{spelling:?} produced {args:?}"
            );
        }
        for nothing in ["", "/", ".", "./", "//"] {
            let args = filter_args(&[nothing.to_string()], &[], vec![]);
            assert!(
                !args.iter().any(|a| a.starts_with("--filter=P ")),
                "{nothing:?} produced {args:?}"
            );
        }
    }

    #[test]
    fn partial_blobs_are_excluded_before_anything_can_include_them() {
        let args = filter_args(
            &["data/".to_string()],
            &["site/renamed-dir-a/inner.txt".to_string()],
            vec!["+ /site/".into(), "+ /site/***".into(), "- *".into()],
        );
        assert_eq!(args[0], "--filter=- .ulak-partial/");
        let partial = 0;
        let held_back = args
            .iter()
            .position(|a| a == "--filter=- /site/renamed-dir-a/inner.txt")
            .expect("held-back rule");
        let protect = args
            .iter()
            .position(|a| a.starts_with("--filter=P "))
            .expect("protect rule");
        let ignores = args
            .iter()
            .position(|a| a == "--exclude-from=-")
            .expect("ignore list");
        let footprint = args
            .iter()
            .position(|a| a == "--filter=+ /site/***")
            .expect("footprint rule");
        let wall = args
            .iter()
            .position(|a| a == "--filter=- *")
            .expect("the wall");
        assert!(
            partial < held_back
                && held_back < protect
                && protect < ignores
                && ignores < footprint
                && footprint < wall,
            "filter order broke: {args:?}"
        );
    }

    #[test]
    fn a_deleted_directory_is_held_back_whole_not_file_by_file() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path();
        std::fs::create_dir_all(anchor.join("site")).unwrap();
        std::fs::write(anchor.join("site/here.txt"), b"x").unwrap();

        assert_eq!(
            hold_at_the_highest_gap(anchor, "site/gone/inner.txt"),
            "site/gone/"
        );
        assert_eq!(
            hold_at_the_highest_gap(anchor, "site/here.txt"),
            "site/here.txt"
        );
        assert_eq!(hold_at_the_highest_gap(anchor, "site/a/b/c.txt"), "site/a/");
    }

    fn write_at(path: &std::path::Path, body: &[u8], secs: u64, nanos: u32) {
        std::fs::write(path, body).unwrap();
        let when = std::time::UNIX_EPOCH + std::time::Duration::new(secs, nanos);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(when))
            .unwrap();
    }

    #[test]
    fn a_same_size_save_inside_one_second_is_invisible_to_the_quick_check() {
        let rsync = local_rsync().expect("rsync >= 3.2 — ulak states the same requirement");
        let tmp = tempfile::tempdir().unwrap();
        let (from, to) = (tmp.path().join("a"), tmp.path().join("b"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        let page = from.join("index.html");
        let second = 1_760_000_000;
        write_at(&page, b"<h1>service-edit-v3</h1>", second, 0);

        let push = |extra: &[&str]| {
            let mut cmd = Command::new(&rsync);
            cmd.args([
                "--recursive",
                "--links",
                "--perms",
                "--times",
                "--delay-updates",
                "--partial-dir=.ulak-partial",
                "--itemize-changes",
            ]);
            cmd.args(extra);
            cmd.arg("--")
                .arg(format!("{}/", from.display()))
                .arg(format!("{}/", to.display()));
            let out = crate::proc::run_bounded(&mut cmd, None, crate::proc::PROBE).unwrap();
            assert_eq!(out.status.code(), Some(0), "rsync itself must not fail");
        };

        push(&[]);
        assert_eq!(
            std::fs::read_to_string(to.join("index.html")).unwrap(),
            "<h1>service-edit-v3</h1>",
            "the first push is the ordinary case and has to work"
        );

        write_at(&page, b"<h1>service-edit-v5</h1>", second, 0);
        push(&[]);
        assert_eq!(
            std::fs::read_to_string(to.join("index.html")).unwrap(),
            "<h1>service-edit-v3</h1>",
            "rsync's quick check is size + mtime-to-the-second: if this \
             now says v5, rsync has changed and the exact passes can drop \
             `--checksum`"
        );

        push(&["--checksum"]);
        assert_eq!(
            std::fs::read_to_string(to.join("index.html")).unwrap(),
            "<h1>service-edit-v5</h1>",
            "--checksum is what the exact passes carry, and it has to be \
             enough on its own"
        );
    }

    #[test]
    fn the_survey_selects_by_content_and_only_the_exact_passes_checksum() {
        let mine = include_str!("sync.rs");
        let body = |name: &str| {
            let at = mine.find(name).unwrap_or_else(|| panic!("{name} exists"));
            &mine[at..][..mine[at..].find("\n}\n").expect("it ends")]
        };

        let push = body("fn push_and_claim");
        assert!(
            push.contains("push_selection(") && push.contains("dir_selection("),
            "the push must take its names from the survey, never from a traversal alone"
        );
        for flag in ["--checksum", "--files-from=-", "--from0"] {
            assert!(
                body("fn offer_again").contains(flag),
                "the warm catch-up pass has to carry {flag}"
            );
        }
        assert!(
            body("fn pull(").contains("--checksum") && body("fn pull(").contains("pull_selection("),
            "the exact pull judges the selected names by content"
        );

        let main = body("fn rsync_pass_dir");
        for flag in ["--ignore-times", "--checksum"] {
            assert!(
                !main.contains(flag),
                "{flag} is on the MAIN pass, which is the cost this design \
                 exists to avoid — a ten-thousand file workspace pays it on \
                 every reconcile and the service gets turned off"
            );
        }
        // Spelled at runtime so this test does not match itself.
        for gone in [
            format!("hidden_by_{}", "the_quick_check"),
            format!("push_{}", "window"),
        ] {
            assert!(
                !mine.contains(&gone),
                "{gone} came back: a content survey needs no catch-up"
            );
        }
    }

    #[test]
    fn the_survey_selects_exactly_the_differing_leaves_each_side_may_take() {
        let v = |s: &str| Some(s.to_owned());
        let rows = [
            // (name, base, local, remote)
            ("same", v("a"), v("a"), v("a")),
            ("edited", v("a"), v("b"), v("a")),
            ("new", None, v("b"), None),
            ("generated", v("a"), v("a"), v("c")),
            ("conflict", v("a"), v("b"), v("c")),
            ("vanished", v("a"), None, v("a")),
            ("unknown", None, v("b"), v("c")),
            ("restore", v("a"), v("a"), None),
        ];
        let column = |index: usize| {
            rows.iter()
                .map(|(name, base, local, remote)| {
                    let value = [base, local, remote][index].clone();
                    ((*name).to_owned(), value)
                })
                .collect::<crate::baseline::Contents>()
        };
        let base = column(0);
        let local = column(1);
        let remote = column(2);

        let (held, selected) =
            push_selection(crate::config::NoHistory::Hold, &base, &local, &remote);
        assert_eq!(selected, ["edited", "new", "restore"]);
        assert_eq!(held, ["conflict", "generated", "unknown"]);
        let (held, selected) =
            push_selection(crate::config::NoHistory::Send, &base, &local, &remote);
        assert_eq!(selected, ["edited", "new", "restore", "unknown"]);
        assert_eq!(held, ["conflict", "generated"]);

        let (_, selected) = pull_selection(&base, &local, &remote);
        assert_eq!(selected, ["generated"]);
        let (held, _) = push_selection(crate::config::NoHistory::Hold, &base, &local, &remote);
        assert_eq!(
            conflicts_among(&held, &base, &local, &remote),
            ["conflict", "unknown"]
        );
        let (held, _) = push_selection(crate::config::NoHistory::Send, &base, &local, &remote);
        assert_eq!(conflicts_among(&held, &base, &local, &remote), ["conflict"]);
        let (held, _) = pull_selection(&base, &local, &remote);
        assert_eq!(held, ["conflict", "edited", "new", "unknown", "vanished"]);

        let dirs = |rows: &[(&str, Option<&str>)]| {
            rows.iter()
                .map(|(p, v)| ((*p).to_owned(), v.map(str::to_owned)))
                .collect::<crate::baseline::Contents>()
        };
        let local_dirs = dirs(&[
            ("same", Some("d:755")),
            ("remoded", Some("d:750")),
            ("missing", Some("d:755")),
            ("gone", None),
        ]);
        let remote_dirs = dirs(&[
            ("same", Some("d:755")),
            ("remoded", Some("d:755")),
            ("missing", None),
            ("gone", Some("d:755")),
        ]);
        assert_eq!(
            dir_selection(&local_dirs, &remote_dirs),
            ["missing", "remoded"]
        );
    }

    #[test]
    fn a_directory_named_to_a_selected_pass_is_created_without_recursing() {
        use std::os::unix::fs::PermissionsExt;
        let rsync = local_rsync().expect("rsync >= 3.2 — ulak states the same requirement");
        let tmp = tempfile::tempdir().unwrap();
        let (from, to) = (tmp.path().join("a"), tmp.path().join("b"));
        std::fs::create_dir_all(from.join("site/empty")).unwrap();
        std::fs::create_dir_all(from.join("site/deep/er")).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(from.join("site/deep/er/f.txt"), b"f").unwrap();
        std::fs::write(from.join("site/deep/er/skip.txt"), b"s").unwrap();
        std::fs::set_permissions(
            from.join("site/empty"),
            std::fs::Permissions::from_mode(0o750),
        )
        .unwrap();

        let mut cmd = Command::new(&rsync);
        cmd.args([
            "--recursive",
            "--links",
            "--perms",
            "--times",
            "--itemize-changes",
            "--from0",
            "--no-recursive",
            "--files-from=-",
            "--ignore-missing-args",
            "--checksum",
        ]);
        cmd.arg("--")
            .arg(format!("{}/", from.display()))
            .arg(format!("{}/", to.display()));
        let out = crate::proc::run_bounded(
            &mut cmd,
            Some(b"site/empty\0site/deep/er/f.txt\0".to_vec()),
            crate::proc::PROBE,
        )
        .unwrap();
        assert_eq!(out.status.code(), Some(0), "rsync itself must not fail");
        assert_eq!(
            std::fs::metadata(to.join("site/empty"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o750,
            "a named directory arrives with its mode"
        );
        assert_eq!(std::fs::read(to.join("site/deep/er/f.txt")).unwrap(), b"f");
        assert!(
            !to.join("site/deep/er/skip.txt").exists(),
            "naming a directory must not recurse into it"
        );
    }

    #[test]
    fn only_a_known_change_on_the_server_keeps_a_deleted_file_there() {
        let a = "f:420:a".to_owned();
        let b = "f:420:b".to_owned();
        let sent_b = std::collections::BTreeSet::from([b.clone()]);
        let sent_a = std::collections::BTreeSet::from([a.clone()]);
        assert!(moved_on_the_server(Some(&a), None, Some(&b)));
        assert!(
            moved_on_the_server(Some(&a), Some(&sent_a), Some(&b)),
            "a send of other bytes does not explain the server's copy"
        );
        assert!(
            !moved_on_the_server(Some(&a), Some(&sent_b), Some(&b)),
            "the server holds ulak's own unconfirmed upload"
        );
        assert!(!moved_on_the_server(Some(&a), None, Some(&a)));
        assert!(!moved_on_the_server(None, None, Some(&b)));
        assert!(!moved_on_the_server(Some(&a), None, None));
        assert!(!moved_on_the_server(None, None, None));
    }

    #[test]
    fn only_the_rows_the_server_changed_are_spared_and_the_rest_are_deleted() {
        let local = tempfile::tempdir().unwrap();
        let (project, ssh) = helper_project(local.path());
        let state = project.state_key(&ssh.dest);
        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        let (a, b, c) = (
            "f:420:a".to_string(),
            "f:420:b".to_string(),
            "f:420:c".to_string(),
        );
        common
            .record(crate::baseline::Contents::from([
                ("edited.rs".into(), Some(a.clone())),
                ("gone.rs".into(), Some(a.clone())),
                ("same.rs".into(), Some(a.clone())),
                ("uploaded.rs".into(), Some(a.clone())),
            ]))
            .unwrap();
        common
            .record_unconfirmed(std::collections::BTreeMap::from([(
                "uploaded.rs".to_string(),
                c.clone(),
            )]))
            .unwrap();
        let remote = crate::baseline::Contents::from([
            ("edited.rs".into(), Some(b.clone())),
            ("gone.rs".into(), None),
            ("same.rs".into(), Some(a.clone())),
            ("unagreed.rs".into(), Some(b.clone())),
            ("uploaded.rs".into(), Some(c.clone())),
        ]);
        let doomed = [
            "edited.rs",
            "gone.rs",
            "same.rs",
            "unagreed.rs",
            "uploaded.rs",
        ]
        .map(String::from)
        .to_vec();
        let (deleted, spared) = split_moved(doomed, &common, &remote);
        assert_eq!(
            deleted,
            ["gone.rs", "same.rs", "unagreed.rs", "uploaded.rs"]
        );
        assert_eq!(spared, ["edited.rs"]);
    }

    #[test]
    fn a_notice_an_include_rescues_is_rescanned_as_the_full_walk_would() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path();
        let write = |rel: &str| {
            let p = anchor.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, rel).unwrap();
            p
        };
        for rel in ["app/a.rs", "secrets/keep/prod.env", "secrets/junk.tmp"] {
            write(rel);
        }
        let cfg = crate::config::SyncCfg {
            exclude: vec!["secrets/".into(), "node_modules/".into()],
            include: vec!["secrets/keep/*.env".into()],
            protect: vec![],
            max_delete: crate::config::DeleteBudget::Limit(25),
            no_history: crate::config::NoHistory::Send,
        };
        let fp = inventory_footprint(anchor);
        let previous = walk::plan_in(anchor, anchor, &cfg, &fp.build_filter()).unwrap();
        assert!(previous.kept.contains(&b"secrets/keep/prod.env".to_vec()));

        let rescued = write("secrets/keep/stage.env");
        write("secrets/keep/junk.tmp");
        let (plan, scopes) = rescanned_plan(&cfg, &fp, &previous, &[rescued].into_iter().collect())
            .unwrap()
            .expect("a rescan answers it");
        assert_eq!(scopes, [anchor.join("secrets/keep")]);
        let full = walk::plan_in(anchor, anchor, &cfg, &fp.build_filter()).unwrap();
        assert!(
            plan.kept.contains(&b"secrets/keep/stage.env".to_vec()),
            "a file the include rescues must not wait for the next full walk"
        );
        assert_eq!(plan.kept, full.kept);
        assert_eq!(plan.kept_dirs, full.kept_dirs);
        assert_eq!(plan.excludes, full.excludes);
        let noise = write("node_modules/pkg/x.js");
        let (same, scopes) = rescanned_plan(&cfg, &fp, &previous, &[noise].into_iter().collect())
            .unwrap()
            .expect("nothing reaches into node_modules");
        assert!(scopes.is_empty());
        assert_eq!(same.kept, previous.kept);
    }

    #[test]
    fn a_rescanned_directory_answers_as_the_full_walk_would() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path();
        let write = |rel: &str| {
            let p = anchor.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, rel).unwrap();
            p
        };
        for rel in [
            "app/src/a.rs",
            "app/src/b.rs",
            "app/src/old.log",
            "app/build/out.o",
            "lib/c.rs",
            "docs/d.md",
        ] {
            write(rel);
        }
        let cfg = crate::config::SyncCfg {
            exclude: vec!["*.log".into(), "build/".into()],
            include: vec![],
            protect: vec![],
            max_delete: crate::config::DeleteBudget::Limit(25),
            no_history: crate::config::NoHistory::Send,
        };
        let fp = inventory_footprint(anchor);
        let full = || {
            let mut plan = walk::plan_in(anchor, anchor, &cfg, &fp.build_filter()).unwrap();
            plan.kept.sort();
            plan.kept_dirs.sort();
            plan.excludes.sort();
            plan
        };
        let previous = full();
        assert!(previous.kept.contains(&b"app/src/a.rs".to_vec()));
        assert!(previous.excludes.contains(&b"app/build".to_vec()));

        let new = write("app/src/new.rs");
        let log = write("app/src/new.log");
        let gone = anchor.join("lib/c.rs");
        std::fs::remove_file(&gone).unwrap();
        let paths = [new, log, gone].into_iter().collect();
        let (plan, scopes) = rescanned_plan(&cfg, &fp, &previous, &paths)
            .unwrap()
            .expect("leaves under known directories are rescanned");
        assert_eq!(scopes, [anchor.join("app/src"), anchor.join("lib")]);
        let expected = full();
        assert_eq!(plan.kept, expected.kept);
        assert_eq!(plan.kept_dirs, expected.kept_dirs);
        assert_eq!(plan.excludes, expected.excludes);
        assert!(plan.kept.contains(&b"app/src/new.rs".to_vec()));
        assert!(!plan.kept.contains(&b"lib/c.rs".to_vec()));
        assert!(plan.excludes.contains(&b"app/src/new.log".to_vec()));

        let ignored = write("app/build/more.o");
        let (same, scopes) = rescanned_plan(&cfg, &fp, &previous, &[ignored].into_iter().collect())
            .unwrap()
            .unwrap();
        assert!(scopes.is_empty());
        assert_eq!(same.kept, previous.kept);

        let (again, scopes) = rescanned_plan(
            &cfg,
            &fp,
            &previous,
            &[anchor.join("app/src")].into_iter().collect(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(scopes, [anchor.join("app/src")]);
        let mut only_app_src = previous.kept.clone();
        only_app_src.push(b"app/src/new.rs".to_vec());
        only_app_src.sort();
        assert_eq!(
            again.kept, only_app_src,
            "a rescan of app/src learns its new leaf and nothing about lib/"
        );
        std::fs::create_dir(anchor.join("app/src/.ulak-partial")).unwrap();
        std::fs::write(anchor.join("app/src/.ulak-partial/tmp"), "half").unwrap();
        let (staged, scopes) = rescanned_plan(
            &cfg,
            &fp,
            &previous,
            &[anchor.join("app/src/.ulak-partial")].into_iter().collect(),
        )
        .unwrap()
        .expect("rsync's staging directory is excluded by the parent's rescan");
        assert_eq!(scopes, [anchor.join("app/src")]);
        assert_eq!(staged.kept, only_app_src);
        assert!(staged.excludes.contains(&b"app/src/.ulak-partial".to_vec()));
        std::fs::create_dir(anchor.join("app/src/sub")).unwrap();
        std::fs::write(anchor.join("app/src/sub/deep.rs"), "x").unwrap();
        let (grown, _) = rescanned_plan(
            &cfg,
            &fp,
            &previous,
            &[anchor.join("app/src/sub")].into_iter().collect(),
        )
        .unwrap()
        .unwrap();
        assert!(
            grown.kept_dirs.contains(&b"app/src/sub".to_vec())
                && grown.kept.contains(&b"app/src/sub/deep.rs".to_vec()),
            "a new directory is listed by the parent's rescan; its leaves have no known parent yet"
        );
        let temporary = [anchor.join("app/src/.ulak-partial/gone.tmp")]
            .into_iter()
            .collect();
        let (untouched, scopes) = rescanned_plan(&cfg, &fp, &previous, &temporary)
            .unwrap()
            .unwrap();
        assert!(scopes.is_empty());
        assert_eq!(untouched.kept, previous.kept);
        std::fs::remove_dir_all(anchor.join("app/src/.ulak-partial")).unwrap();
        let (_, scopes) = rescanned_plan(&cfg, &fp, &previous, &temporary)
            .unwrap()
            .unwrap();
        assert_eq!(scopes, [anchor.join("app/src")]);
    }

    #[test]
    fn a_refused_batch_holds_what_moved_and_retires_what_it_never_sent() {
        let selected: Vec<String> = ["a.rs", "app/first.rs", "b.rs", "big.bin", "new.rs"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let refused = vec![
            ("app/first.rs".to_string(), "missing parent".to_string()),
            ("b.rs".to_string(), "differs".to_string()),
            ("big.bin".to_string(), "needs rsync".to_string()),
            ("new.rs".to_string(), "exists".to_string()),
        ];
        let (rsync, held) = split_refusal(&selected, &refused);
        assert_eq!(rsync, ["a.rs", "app/first.rs"]);
        assert_eq!(
            held.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
            ["b.rs", "big.bin", "new.rs"]
        );

        let written = [b"a.rs".to_vec(), b"new.rs".to_vec()];
        let fresh = fresh_claims(&written, |name| name == "a.rs");
        assert_eq!(
            fresh,
            ["new.rs"],
            "only a claim the ledger did not hold before is fresh"
        );

        let mine = include_str!("sync.rs");
        for name in ["fn stream_structure", "fn push_and_claim"] {
            let at = mine.find(name).unwrap();
            let body = &mine[at..][..mine[at..].find("\n}\n").unwrap()];
            assert!(
                body.contains("fresh_claims(") && body.matches("ledger::store(").count() >= 2,
                "{name} must claim before the exchange and retire the fresh claims after a refusal"
            );
        }
    }

    #[test]
    fn a_named_file_under_an_excluded_folder_is_not_claimed() {
        let local = tempfile::tempdir().unwrap();
        let (mut project, _ssh) = helper_project(local.path());
        let anchor = local.path().to_path_buf();
        std::fs::create_dir_all(anchor.join("config")).unwrap();
        std::fs::write(anchor.join("config/app.env"), "A=1\n").unwrap();
        std::fs::write(anchor.join("config/other.conf"), "x\n").unwrap();
        let entry = |rel: &str, is_dir: bool, why: crate::footprint::Why| crate::footprint::Entry {
            local: anchor.join(rel),
            is_dir,
            exists: true,
            empty: false,
            why,
            service: "app".into(),
            writable: false,
        };
        let fp = Footprint {
            anchor: anchor.clone(),
            entries: vec![
                entry("config", true, crate::footprint::Why::Volume),
                entry("config/app.env", false, crate::footprint::Why::EnvFile),
            ],
            server_refs: Vec::new(),
            whole_anchor: false,
            contexts: Vec::new(),
            pinned: Vec::new(),
            model_json: String::new(),
        };

        let kept = checked_plan(&project, &fp).unwrap().kept;
        assert!(kept.contains(&b"config/app.env".to_vec()), "{kept:?}");

        project.config.sync.exclude = vec!["config/".into()];
        let plan = checked_plan(&project, &fp).unwrap();
        assert!(plan.kept.is_empty(), "{:?}", plan.kept);
        assert_eq!(plan.excludes, [b"config".to_vec()]);
    }

    fn helper_project(local: &std::path::Path) -> (Project, Ssh) {
        std::fs::write(local.join("compose.yaml"), "services: {}\n").unwrap();
        let inv =
            crate::invocation::Invocation::capture_in(local, &[], Default::default()).unwrap();
        let project = Project {
            config_home: local.to_path_buf(),
            anchor: local.to_path_buf(),
            name: "channel".into(),
            identity: "channel".into(),
            stack_pin: None,
            config: Default::default(),
            workspace_key: crate::config::WorkspaceKey::from_namespace("channel", local).unwrap(),
            inv,
        };
        let ssh = Ssh::new_in("unused", &Default::default(), false, local).unwrap();
        (project, ssh)
    }

    #[test]
    fn a_content_refusal_over_the_channel_is_a_conflict_not_an_rsync_fallback() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (project, ssh) = helper_project(local.path());
        let rel = "file.rs";
        let rp = remote.path().join(rel);
        std::fs::write(&rp, b"common ancestor").unwrap();
        let ancestor = crate::baseline::fingerprint(&rp).unwrap();
        let lp = local.path().join(rel);
        std::fs::write(&lp, b"local edit").unwrap();
        let surveyed = std::collections::BTreeMap::from([(rel.to_string(), ancestor)]);
        let replace = || {
            let mut batch = crate::stream::Batch::new();
            batch
                .add(
                    local.path(),
                    &lp,
                    &crate::selection::Stamp::read(&lp).unwrap(),
                    false,
                )
                .unwrap();
            batch.guard(&surveyed);
            batch
        };
        let mut channel = Some(crate::stream::local_helper(remote.path()));
        let sent = channel_send(&project, &ssh, &mut channel, replace()).unwrap();
        assert!(
            matches!(sent, Sent::Applied(_)),
            "an unmoved server copy is replaced"
        );
        assert_eq!(std::fs::read(&rp).unwrap(), b"local edit");
        std::fs::write(&rp, b"new server work").unwrap();
        let sent = channel_send(&project, &ssh, &mut channel, replace()).unwrap();
        let Sent::Refused(refused) = sent else {
            panic!("a content refusal must come back by name, never as the rsync fallback");
        };
        assert_eq!(refused[0].0, rel);
        assert_ne!(refused[0].1, "needs rsync");
        assert_eq!(std::fs::read(&rp).unwrap(), b"new server work");
        let selected = vec![rel.to_string()];
        let (rsync, held) = split_refusal(&selected, &refused);
        assert!(rsync.is_empty(), "nothing of this batch may go to rsync");
        assert_eq!(held[0].0, rel);
    }

    #[test]
    fn a_large_server_copy_is_compared_before_the_channel_answers() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (project, ssh) = helper_project(local.path());
        let (rp, lp) = (remote.path().join("file.rs"), local.path().join("file.rs"));
        let send = |surveyed: &crate::baseline::Contents| {
            let mut batch = crate::stream::Batch::new();
            batch
                .add(
                    local.path(),
                    &lp,
                    &crate::selection::Stamp::read(&lp).unwrap(),
                    false,
                )
                .unwrap();
            batch.guard(surveyed);
            batch
        };
        let mut channel = Some(crate::stream::local_helper(remote.path()));

        std::fs::write(&rp, vec![b'S'; 1024 * 1024 + 1]).unwrap();
        let surveyed = std::collections::BTreeMap::from([(
            "file.rs".to_string(),
            crate::baseline::fingerprint(&rp).unwrap(),
        )]);
        std::fs::write(&lp, b"local edit").unwrap();
        let sent = channel_send(&project, &ssh, &mut channel, send(&surveyed)).unwrap();
        assert!(
            matches!(sent, Sent::Applied(_)),
            "an unmoved large copy is replaced"
        );
        assert_eq!(std::fs::read(&rp).unwrap(), b"local edit");

        let surveyed = std::collections::BTreeMap::from([(
            "file.rs".to_string(),
            crate::baseline::fingerprint(&rp).unwrap(),
        )]);
        let remote_work = vec![b'R'; 1024 * 1024 + 1];
        std::fs::write(&rp, &remote_work).unwrap();
        std::fs::write(&lp, b"a second local edit").unwrap();
        let Sent::Refused(refused) =
            channel_send(&project, &ssh, &mut channel, send(&surveyed)).unwrap()
        else {
            panic!("a server copy that moved must be refused");
        };
        assert_eq!(std::fs::read(&rp).unwrap(), remote_work);
        assert_eq!(refused[0].1, "differs", "compared, not waved on by size");
        let (rsync, held) = split_refusal(&["file.rs".to_string()], &refused);
        assert!(
            rsync.is_empty(),
            "the move must not reach rsync: {refused:?}"
        );
        assert_eq!(held[0].0, "file.rs");
    }

    #[test]
    fn a_lost_receipt_keeps_the_claim_and_remembers_what_was_sent() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (project, mut ssh) = helper_project(local.path());
        ssh.offline();
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let lp = local.path().join("new.rs");
        std::fs::write(&lp, b"local new file").unwrap();
        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        let mut session = Session {
            stream: Some(crate::stream::local_helper_losing_receipts(remote.path())),
            ..Session::default()
        };
        let observed = std::collections::BTreeMap::from([(
            lp.clone(),
            crate::selection::Stamp::read(&lp).unwrap(),
        )]);
        let result = stream_structure(
            &project,
            &inventory_footprint(local.path()),
            &ssh,
            &mut session,
            &mut common,
            &state,
            &[b"new.rs".to_vec()],
            &[],
            &observed,
            true,
        );
        assert!(result.is_err(), "no receipt is an error");
        assert_eq!(
            std::fs::read(remote.path().join("new.rs")).unwrap(),
            b"local new file",
            "the helper applied the create before its receipt was lost"
        );
        std::fs::remove_file(&lp).unwrap();
        let unclaimed = crate::selection::unclaimed(
            b"new.rs\0",
            &ledger::synced_files(&state),
            &crate::selection::Excludes::new([]),
        )
        .unwrap();
        assert!(
            unclaimed.is_empty(),
            "the upload must not look server-born: {unclaimed:?}"
        );
        let sent = common.unconfirmed("new.rs").cloned();
        assert!(sent.is_some(), "what was sent is remembered");
        assert!(common.get("new.rs").is_none(), "and is not common content");

        let server = crate::baseline::fingerprint(&remote.path().join("new.rs")).unwrap();
        let doomed = ledger::doomed(&state, local.path(), &[]);
        assert_eq!(doomed, ["new.rs"]);
        let remote_view = crate::baseline::Contents::from([("new.rs".to_string(), server)]);
        let kept =
            retire_never_landed(&state, local.path(), &mut common, &remote_view, doomed).unwrap();
        assert_eq!(kept, ["new.rs"], "the upload is ulak's to delete");
    }

    #[test]
    fn a_lost_refusal_on_the_restart_push_never_licenses_deleting_server_work() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (mut project, mut ssh) = helper_project(local.path());
        project.config.sync.no_history = crate::config::NoHistory::Hold;
        ssh.offline();
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let lp = local.path().join("new.rs");
        std::fs::write(&lp, b"local new file").unwrap();
        let mut cache = crate::hashcache::Cache::open(&state, local.path());
        let local_content = cache.fingerprint(local.path(), "new.rs").unwrap();
        let mut survey = Survey {
            plan: walk::WalkReport {
                kept: vec![b"new.rs".to_vec()],
                ..Default::default()
            },
            local: crate::baseline::Contents::from([("new.rs".into(), local_content)]),
            remote: crate::baseline::Contents::from([("new.rs".into(), None)]),
            local_dirs: Default::default(),
            remote_dirs: Default::default(),
            listing: None,
            returning_when_listed: Default::default(),
            common: crate::baseline::State::load(&state, local.path()).unwrap(),
            cache,
            conflicts: Default::default(),
            overwrite: Default::default(),
        };
        let rp = remote.path().join("new.rs");
        std::fs::write(&rp, b"server's own work").unwrap();
        let mut channel = Some(crate::stream::local_helper_losing_receipts(remote.path()));
        let result = push_and_claim(
            &PathBuf::from("rsync-not-invoked"),
            &project,
            &inventory_footprint(local.path()),
            &ssh,
            &mut survey,
            &state,
            &crate::proc::Budget::new(crate::proc::RECONCILE),
            &mut channel,
        );
        assert!(result.is_err(), "the fence cannot reach an offline server");
        assert_eq!(std::fs::read(&rp).unwrap(), b"server's own work");
        std::fs::remove_file(&lp).unwrap();
        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        assert!(
            common.unconfirmed("new.rs").is_some(),
            "recorded before the exchange"
        );
        let remote_view = crate::baseline::Contents::from([(
            "new.rs".into(),
            crate::baseline::fingerprint(&rp).unwrap(),
        )]);
        let doomed = ledger::doomed(&state, local.path(), &[]);
        assert_eq!(doomed, ["new.rs"], "the claim stands until it is judged");
        let doomed =
            retire_never_landed(&state, local.path(), &mut common, &remote_view, doomed).unwrap();
        assert!(doomed.is_empty(), "the server's own file is never deleted");
    }

    fn one_file_survey(project: &Project, ssh: &Ssh, remote: Option<String>) -> Survey {
        let state = project.state_key(&ssh.dest);
        let mut cache = crate::hashcache::Cache::open(&state, &project.anchor);
        let local = cache.fingerprint(&project.anchor, "new.rs").unwrap();
        Survey {
            plan: walk::WalkReport {
                kept: vec![b"new.rs".to_vec()],
                ..Default::default()
            },
            local: crate::baseline::Contents::from([("new.rs".into(), local)]),
            remote: crate::baseline::Contents::from([("new.rs".into(), remote)]),
            local_dirs: Default::default(),
            remote_dirs: Default::default(),
            listing: None,
            returning_when_listed: Default::default(),
            common: crate::baseline::State::load(&state, &project.anchor).unwrap(),
            cache,
            conflicts: Default::default(),
            overwrite: Default::default(),
        }
    }

    fn conflict_survey(
        project: &Project,
        ssh: &Ssh,
        remote: &std::path::Path,
        agreed: &[(&str, &[u8])],
        names: &[&str],
    ) -> Survey {
        let state = project.state_key(&ssh.dest);
        let mut cache = crate::hashcache::Cache::open(&state, &project.anchor);
        let mut local = crate::baseline::Contents::new();
        let mut theirs = crate::baseline::Contents::new();
        for name in names {
            local.insert(
                name.to_string(),
                cache.fingerprint(&project.anchor, name).unwrap(),
            );
            theirs.insert(
                name.to_string(),
                crate::baseline::fingerprint(&remote.join(name)).unwrap(),
            );
        }
        let mut common = crate::baseline::State::load(&state, &project.anchor).unwrap();
        common
            .record(
                agreed
                    .iter()
                    .map(|(name, bytes)| {
                        (
                            name.to_string(),
                            Some(crate::baseline::regular(bytes, 0o100644)),
                        )
                    })
                    .collect(),
            )
            .unwrap();
        Survey {
            plan: walk::WalkReport {
                kept: names.iter().map(|n| n.as_bytes().to_vec()).collect(),
                ..Default::default()
            },
            local,
            remote: theirs,
            local_dirs: Default::default(),
            remote_dirs: Default::default(),
            listing: None,
            returning_when_listed: Default::default(),
            common,
            cache,
            conflicts: Default::default(),
            overwrite: Default::default(),
        }
    }

    fn two_conflicts(local: &std::path::Path, remote: &std::path::Path) {
        for name in ["a.rs", "b.rs"] {
            std::fs::write(local.join(name), format!("mine {name}")).unwrap();
            std::fs::write(remote.join(name), format!("the server's {name}")).unwrap();
        }
    }

    const AGREED: &[(&str, &[u8])] = &[("a.rs", b"agreed a.rs"), ("b.rs", b"agreed b.rs")];

    fn the_one_push(
        project: &Project,
        ssh: &Ssh,
        survey: &mut Survey,
        channel: &mut Option<crate::stream::Client>,
    ) {
        push_and_claim(
            &PathBuf::from("rsync-not-invoked"),
            project,
            &inventory_footprint(&project.anchor),
            ssh,
            survey,
            &project.state_key(&ssh.dest),
            &crate::proc::Budget::new(crate::proc::RECONCILE),
            channel,
        )
        .expect("the push");
    }

    fn reloaded(project: &Project, ssh: &Ssh, name: &str) -> Option<String> {
        crate::baseline::State::load(&project.state_key(&ssh.dest), &project.anchor)
            .unwrap()
            .get(name)
            .cloned()
    }

    #[test]
    fn keep_local_sends_only_the_named_conflict_and_records_the_agreement() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (project, mut ssh) = helper_project(local.path());
        ssh.offline();
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        two_conflicts(local.path(), remote.path());
        let mut survey = conflict_survey(&project, &ssh, remote.path(), AGREED, &["a.rs", "b.rs"]);
        let mut channel = Some(crate::stream::local_helper(remote.path()));
        let resolve = resolution(&["a.rs".into()], &[], false).unwrap();
        take_sides(
            &project,
            &inventory_footprint(local.path()),
            &ssh,
            &resolve,
            &mut survey,
            &[],
            &mut channel,
        )
        .unwrap();
        the_one_push(&project, &ssh, &mut survey, &mut channel);

        assert_eq!(
            std::fs::read(remote.path().join("a.rs")).unwrap(),
            b"mine a.rs"
        );
        assert_eq!(
            std::fs::read(local.path().join("a.rs")).unwrap(),
            b"mine a.rs"
        );
        assert_eq!(
            reloaded(&project, &ssh, "a.rs"),
            Some(crate::baseline::regular(b"mine a.rs", 0o100644)),
            "the agreement is on disk, not only in the survey"
        );
        assert!(resolve.settled(&survey, true).is_empty());

        assert_eq!(survey.conflicts.iter().collect::<Vec<_>>(), ["b.rs"]);
        assert_eq!(
            std::fs::read(remote.path().join("b.rs")).unwrap(),
            b"the server's b.rs"
        );
        assert_eq!(
            std::fs::read(local.path().join("b.rs")).unwrap(),
            b"mine b.rs"
        );
        assert_eq!(
            reloaded(&project, &ssh, "b.rs"),
            Some(crate::baseline::regular(b"agreed b.rs", 0o100644))
        );
    }

    #[test]
    fn keep_local_never_overwrites_a_server_copy_newer_than_the_one_chosen_over() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (project, mut ssh) = helper_project(local.path());
        ssh.offline();
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        two_conflicts(local.path(), remote.path());
        let mut survey = conflict_survey(&project, &ssh, remote.path(), AGREED, &["a.rs"]);
        let mut channel = Some(crate::stream::local_helper(remote.path()));
        let resolve = resolution(&["a.rs".into()], &[], false).unwrap();
        take_sides(
            &project,
            &inventory_footprint(local.path()),
            &ssh,
            &resolve,
            &mut survey,
            &[],
            &mut channel,
        )
        .unwrap();
        std::fs::write(remote.path().join("a.rs"), b"newer server work").unwrap();
        the_one_push(&project, &ssh, &mut survey, &mut channel);
        survey.finish().unwrap();

        assert_eq!(
            std::fs::read(remote.path().join("a.rs")).unwrap(),
            b"newer server work"
        );
        assert_eq!(
            std::fs::read(local.path().join("a.rs")).unwrap(),
            b"mine a.rs"
        );
        assert_eq!(survey.conflicts.iter().collect::<Vec<_>>(), ["a.rs"]);
        assert_eq!(resolve.settled(&survey, true), ["a.rs"]);
        assert_eq!(
            reloaded(&project, &ssh, "a.rs"),
            Some(crate::baseline::regular(b"agreed a.rs", 0o100644)),
            "a compaction after the refusal must not persist the stand-in ancestor"
        );
    }

    #[test]
    fn keep_remote_lands_the_servers_copy_and_records_the_agreement() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (project, mut ssh) = helper_project(local.path());
        ssh.offline();
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        two_conflicts(local.path(), remote.path());
        let mut survey = conflict_survey(&project, &ssh, remote.path(), AGREED, &["a.rs", "b.rs"]);
        let mut channel = Some(crate::stream::local_helper(remote.path()));
        let resolve = resolution(&[], &["a.rs".into()], false).unwrap();
        take_sides(
            &project,
            &inventory_footprint(local.path()),
            &ssh,
            &resolve,
            &mut survey,
            &[],
            &mut channel,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(local.path().join("a.rs")).unwrap(),
            b"the server's a.rs"
        );
        the_one_push(&project, &ssh, &mut survey, &mut channel);

        assert_eq!(
            std::fs::read(remote.path().join("a.rs")).unwrap(),
            b"the server's a.rs"
        );
        assert_eq!(
            reloaded(&project, &ssh, "a.rs"),
            Some(crate::baseline::regular(b"the server's a.rs", 0o100644))
        );
        assert!(resolve.settled(&survey, true).is_empty());
        assert_eq!(survey.conflicts.iter().collect::<Vec<_>>(), ["b.rs"]);
        assert_eq!(
            std::fs::read(local.path().join("b.rs")).unwrap(),
            b"mine b.rs"
        );
        assert_eq!(
            std::fs::read(remote.path().join("b.rs")).unwrap(),
            b"the server's b.rs"
        );
    }

    #[test]
    fn keep_remote_never_lands_over_a_save_made_after_the_survey() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (project, mut ssh) = helper_project(local.path());
        ssh.offline();
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        two_conflicts(local.path(), remote.path());
        let mut survey = conflict_survey(&project, &ssh, remote.path(), AGREED, &["a.rs"]);
        std::fs::write(local.path().join("a.rs"), b"a later save, longer").unwrap();
        let resolve = resolution(&[], &["a.rs".into()], false).unwrap();
        take_sides(
            &project,
            &inventory_footprint(local.path()),
            &ssh,
            &resolve,
            &mut survey,
            &[],
            &mut Some(crate::stream::local_helper(remote.path())),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(local.path().join("a.rs")).unwrap(),
            b"a later save, longer"
        );
        assert_eq!(
            std::fs::read(remote.path().join("a.rs")).unwrap(),
            b"the server's a.rs"
        );
        assert_eq!(resolve.settled(&survey, true), ["a.rs"]);
        assert_eq!(
            reloaded(&project, &ssh, "a.rs"),
            Some(crate::baseline::regular(b"agreed a.rs", 0o100644))
        );
    }

    #[test]
    fn keep_remote_never_lands_through_a_symlinked_parent() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let (project, mut ssh) = helper_project(local.path());
        ssh.offline();
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        std::fs::create_dir(remote.path().join("dir")).unwrap();
        std::fs::write(remote.path().join("dir/a.rs"), b"the server's").unwrap();
        std::fs::write(elsewhere.path().join("a.rs"), b"mine").unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), local.path().join("dir")).unwrap();
        let agreed: &[(&str, &[u8])] = &[("dir/a.rs", b"agreed")];
        let mut survey = conflict_survey(&project, &ssh, remote.path(), agreed, &["dir/a.rs"]);
        let resolve = resolution(&[], &["dir/a.rs".into()], false).unwrap();
        take_sides(
            &project,
            &inventory_footprint(local.path()),
            &ssh,
            &resolve,
            &mut survey,
            &[],
            &mut Some(crate::stream::local_helper(remote.path())),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(elsewhere.path().join("a.rs")).unwrap(),
            b"mine"
        );
        assert_eq!(resolve.settled(&survey, true), ["dir/a.rs"]);
    }

    #[test]
    fn only_a_diverged_file_can_have_a_side_chosen() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (project, mut ssh) = helper_project(local.path());
        ssh.offline();
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        two_conflicts(local.path(), remote.path());
        std::fs::write(local.path().join("c.rs"), b"agreed c.rs").unwrap();
        std::fs::write(remote.path().join("c.rs"), b"the server's c.rs").unwrap();
        std::fs::write(local.path().join("e.rs"), b"mine e.rs").unwrap();
        std::fs::write(remote.path().join("e.rs"), b"agreed e.rs").unwrap();
        std::fs::write(local.path().join("d.rs"), b"mine d.rs").unwrap();
        std::fs::write(local.path().join("f.rs"), b"same").unwrap();
        std::fs::write(remote.path().join("f.rs"), b"same").unwrap();
        let agreed: &[(&str, &[u8])] = &[
            ("a.rs", b"agreed a.rs"),
            ("c.rs", b"agreed c.rs"),
            ("d.rs", b"agreed d.rs"),
            ("e.rs", b"agreed e.rs"),
        ];
        let fp = inventory_footprint(local.path());
        for (keep_local, keep_remote, doomed, says) in [
            (
                vec!["c.rs"],
                vec![],
                vec![],
                "--keep-local c.rs: the file is not in conflict — now: only the server changed it, so ulak sync without the flag brings the server's copy home",
            ),
            (
                vec![],
                vec!["a.rs", "e.rs"],
                vec![],
                "--keep-remote e.rs: the file is not in conflict — now: only this machine changed it, so ulak sync without the flag sends this machine's copy",
            ),
            (
                vec!["f.rs"],
                vec![],
                vec![],
                "--keep-local f.rs: both copies already agree",
            ),
            (
                vec![],
                vec!["d.rs"],
                vec![],
                "--keep-remote d.rs: the server has no copy",
            ),
            (
                vec!["nowhere.rs"],
                vec![],
                vec![],
                "--keep-local nowhere.rs: not a file this project synchronizes",
            ),
            (
                vec!["gone.rs"],
                vec![],
                vec!["gone.rs".to_string()],
                "--keep-local gone.rs: the file is deleted here",
            ),
        ] {
            let mut survey = conflict_survey(
                &project,
                &ssh,
                remote.path(),
                agreed,
                &["a.rs", "c.rs", "d.rs", "e.rs", "f.rs"],
            );
            let resolve = resolution(
                &keep_local.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                &keep_remote
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>(),
                false,
            )
            .unwrap();
            let refused = take_sides(
                &project,
                &fp,
                &ssh,
                &resolve,
                &mut survey,
                &doomed,
                &mut Some(crate::stream::local_helper(remote.path())),
            )
            .unwrap_err();
            let said = ui::flatten(&refused);
            assert!(said.contains(says), "{said}");
            assert!(said.contains("now:"), "a next step: {said}");
            assert!(survey.overwrite.is_empty());
        }
        assert_eq!(
            std::fs::read(local.path().join("a.rs")).unwrap(),
            b"mine a.rs"
        );
        assert_eq!(
            std::fs::read(local.path().join("c.rs")).unwrap(),
            b"agreed c.rs"
        );
        assert_eq!(
            std::fs::read(local.path().join("e.rs")).unwrap(),
            b"mine e.rs"
        );
        assert!(!remote.path().join("d.rs").exists());
    }

    #[test]
    fn either_side_settles_a_conflict_with_no_agreed_content() {
        for keep in [KEEP_LOCAL, KEEP_REMOTE] {
            let local = tempfile::tempdir().unwrap();
            let remote = tempfile::tempdir().unwrap();
            let (mut project, mut ssh) = helper_project(local.path());
            project.config.sync.no_history = crate::config::NoHistory::Hold;
            ssh.offline();
            let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
            two_conflicts(local.path(), remote.path());
            let mut survey = conflict_survey(&project, &ssh, remote.path(), &[], &["a.rs"]);
            let mut channel = Some(crate::stream::local_helper(remote.path()));
            let named = vec!["a.rs".to_string()];
            let resolve = if keep == KEEP_LOCAL {
                resolution(&named, &[], false)
            } else {
                resolution(&[], &named, false)
            }
            .unwrap();
            take_sides(
                &project,
                &inventory_footprint(local.path()),
                &ssh,
                &resolve,
                &mut survey,
                &[],
                &mut channel,
            )
            .unwrap();
            the_one_push(&project, &ssh, &mut survey, &mut channel);
            let kept: &[u8] = if keep == KEEP_LOCAL {
                b"mine a.rs"
            } else {
                b"the server's a.rs"
            };
            assert_eq!(
                std::fs::read(local.path().join("a.rs")).unwrap(),
                kept,
                "{keep}"
            );
            assert_eq!(
                std::fs::read(remote.path().join("a.rs")).unwrap(),
                kept,
                "{keep}"
            );
            assert_eq!(
                reloaded(&project, &ssh, "a.rs"),
                Some(crate::baseline::regular(kept, 0o100644)),
                "{keep}"
            );
            assert!(survey.conflicts.is_empty(), "{keep}");
            assert!(resolve.settled(&survey, true).is_empty(), "{keep}");
        }

        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (mut project, mut ssh) = helper_project(local.path());
        project.config.sync.no_history = crate::config::NoHistory::Hold;
        ssh.offline();
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        two_conflicts(local.path(), remote.path());
        let mut survey = conflict_survey(&project, &ssh, remote.path(), &[], &["a.rs"]);
        let mut channel = Some(crate::stream::local_helper(remote.path()));
        let resolve = resolution(&["a.rs".into()], &[], false).unwrap();
        take_sides(
            &project,
            &inventory_footprint(local.path()),
            &ssh,
            &resolve,
            &mut survey,
            &[],
            &mut channel,
        )
        .unwrap();
        std::fs::write(remote.path().join("a.rs"), b"newer server work").unwrap();
        the_one_push(&project, &ssh, &mut survey, &mut channel);
        survey.finish().unwrap();
        assert_eq!(
            std::fs::read(remote.path().join("a.rs")).unwrap(),
            b"newer server work"
        );
        assert_eq!(
            std::fs::read(local.path().join("a.rs")).unwrap(),
            b"mine a.rs"
        );
        assert_eq!(survey.conflicts.iter().collect::<Vec<_>>(), ["a.rs"]);
        assert_eq!(reloaded(&project, &ssh, "a.rs"), None);
        assert!(
            !ledger::synced_files(&project.state_key(&ssh.dest)).contains(&b"a.rs".to_vec()),
            "the refused send's claim is retired"
        );
    }

    #[test]
    fn an_unsettled_choice_fails_with_a_retry_naming_each_flag() {
        let local = tempfile::tempdir().unwrap();
        let (project, _ssh) = helper_project(local.path());
        let resolve = resolution(&["a.rs".into()], &["b c.rs".into()], false).unwrap();
        resolve.fail_unresolved(&[], &project).unwrap();
        let said = ui::flatten(
            &resolve
                .fail_unresolved(&["a.rs".into(), "b c.rs".into()], &project)
                .unwrap_err(),
        );
        assert!(
            said.contains(
                "the conflict in a.rs, b c.rs was not resolved; both copies are preserved"
            ),
            "{said}"
        );
        assert!(said.contains("--keep-local a.rs"), "{said}");
        assert!(said.contains("--keep-remote 'b c.rs'"), "{said}");
    }

    #[test]
    fn without_a_choice_the_same_conflicts_are_held() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (project, mut ssh) = helper_project(local.path());
        ssh.offline();
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        two_conflicts(local.path(), remote.path());
        let mut survey = conflict_survey(&project, &ssh, remote.path(), AGREED, &["a.rs", "b.rs"]);
        let mut channel = Some(crate::stream::local_helper(remote.path()));
        take_sides(
            &project,
            &inventory_footprint(local.path()),
            &ssh,
            &Resolve::default(),
            &mut survey,
            &[],
            &mut channel,
        )
        .unwrap();
        the_one_push(&project, &ssh, &mut survey, &mut channel);
        assert_eq!(
            survey.conflicts.iter().collect::<Vec<_>>(),
            ["a.rs", "b.rs"]
        );
        for name in ["a.rs", "b.rs"] {
            assert_eq!(
                std::fs::read(local.path().join(name)).unwrap(),
                format!("mine {name}").as_bytes()
            );
            assert_eq!(
                std::fs::read(remote.path().join(name)).unwrap(),
                format!("the server's {name}").as_bytes()
            );
        }
    }

    #[test]
    fn a_protective_record_that_cannot_be_written_leaves_no_claim() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (mut project, mut ssh) = helper_project(local.path());
        project.config.sync.no_history = crate::config::NoHistory::Hold;
        ssh.offline();
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let lp = local.path().join("new.rs");
        std::fs::write(&lp, b"local new file").unwrap();
        let mut survey = one_file_survey(&project, &ssh, None);
        survey
            .common
            .record(crate::baseline::Contents::from([(
                "unrelated.rs".into(),
                None,
            )]))
            .unwrap();
        let common_dir = crate::intent::workspace_state_dir_path(&state)
            .unwrap()
            .join("common");
        let journal = std::fs::read_dir(common_dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let parked = journal.with_extension("parked");
        std::fs::rename(&journal, &parked).unwrap();
        std::fs::write(&journal, b"not a directory").unwrap();
        let rp = remote.path().join("new.rs");
        std::fs::write(&rp, b"server's own work").unwrap();
        let result = push_and_claim(
            &PathBuf::from("rsync-not-invoked"),
            &project,
            &inventory_footprint(local.path()),
            &ssh,
            &mut survey,
            &state,
            &crate::proc::Budget::new(crate::proc::RECONCILE),
            &mut Some(crate::stream::local_helper(remote.path())),
        );
        std::fs::remove_file(&journal).unwrap();
        std::fs::rename(&parked, &journal).unwrap();
        assert!(result.is_err(), "the record could not be written");
        assert_eq!(std::fs::read(&rp).unwrap(), b"server's own work");
        std::fs::remove_file(&lp).unwrap();
        assert!(
            ledger::doomed(&state, local.path(), &[]).is_empty(),
            "no claim was made without its record"
        );
    }

    #[test]
    fn a_save_after_the_survey_is_sent_as_it_is_now_and_recorded() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (project, mut ssh) = helper_project(local.path());
        ssh.offline();
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let lp = local.path().join("new.rs");
        let rp = remote.path().join("new.rs");
        std::fs::write(&rp, b"agreed").unwrap();
        let agreed = crate::baseline::fingerprint(&rp).unwrap();
        std::fs::write(&lp, b"save 1").unwrap();
        let mut survey = one_file_survey(&project, &ssh, agreed.clone());
        survey
            .common
            .record(crate::baseline::Contents::from([("new.rs".into(), agreed)]))
            .unwrap();
        std::fs::write(&lp, b"save number two").unwrap();
        push_and_claim(
            &PathBuf::from("rsync-not-invoked"),
            &project,
            &inventory_footprint(local.path()),
            &ssh,
            &mut survey,
            &state,
            &crate::proc::Budget::new(crate::proc::RECONCILE),
            &mut Some(crate::stream::local_helper(remote.path())),
        )
        .expect("the channel carries the save, no rsync");
        assert_eq!(std::fs::read(&rp).unwrap(), b"save number two");
        let sent = crate::baseline::fingerprint(&lp).unwrap();
        assert_eq!(survey.common.get("new.rs"), sent.as_ref());
        assert_eq!(
            crate::baseline::State::load(&state, local.path())
                .unwrap()
                .get("new.rs"),
            sent.as_ref(),
            "the record names what the server holds"
        );
    }

    #[test]
    fn a_conflict_the_push_holds_is_reported_and_both_copies_are_kept() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (mut project, mut ssh) = helper_project(local.path());
        project.config.sync.no_history = crate::config::NoHistory::Hold;
        ssh.offline();
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let lp = local.path().join("new.rs");
        let rp = remote.path().join("new.rs");
        std::fs::write(&lp, b"mine").unwrap();
        std::fs::write(&rp, b"the server's").unwrap();
        let theirs = crate::baseline::fingerprint(&rp).unwrap();
        let mut survey = one_file_survey(&project, &ssh, theirs);
        push_and_claim(
            &PathBuf::from("rsync-not-invoked"),
            &project,
            &inventory_footprint(local.path()),
            &ssh,
            &mut survey,
            &state,
            &crate::proc::Budget::new(crate::proc::RECONCILE),
            &mut Some(crate::stream::local_helper(remote.path())),
        )
        .expect("a held file is not a failed push");
        assert_eq!(
            survey.conflicts.iter().collect::<Vec<_>>(),
            ["new.rs"],
            "no shared history under hold: neither copy is chosen"
        );
        assert_eq!(std::fs::read(&lp).unwrap(), b"mine");
        assert_eq!(std::fs::read(&rp).unwrap(), b"the server's");
    }

    #[test]
    fn a_send_the_server_moved_under_is_reported_as_a_conflict() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (project, mut ssh) = helper_project(local.path());
        ssh.offline();
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let lp = local.path().join("new.rs");
        let rp = remote.path().join("new.rs");
        std::fs::write(&rp, b"agreed").unwrap();
        let agreed = crate::baseline::fingerprint(&rp).unwrap();
        std::fs::write(&lp, b"my edit").unwrap();
        let mut survey = one_file_survey(&project, &ssh, agreed.clone());
        survey
            .common
            .record(crate::baseline::Contents::from([("new.rs".into(), agreed)]))
            .unwrap();
        std::fs::write(&rp, b"the server moved").unwrap();
        push_and_claim(
            &PathBuf::from("rsync-not-invoked"),
            &project,
            &inventory_footprint(local.path()),
            &ssh,
            &mut survey,
            &state,
            &crate::proc::Budget::new(crate::proc::RECONCILE),
            &mut Some(crate::stream::local_helper(remote.path())),
        )
        .expect("a refused send is held, not failed");
        assert_eq!(survey.conflicts.iter().collect::<Vec<_>>(), ["new.rs"]);
        assert_eq!(std::fs::read(&rp).unwrap(), b"the server moved");
        assert_eq!(std::fs::read(&lp).unwrap(), b"my edit");
    }

    /// The step named for pending deletions has to be one that can end
    /// them. Over budget, that is the budget for one sync. Kept by the
    /// server, no budget ever stood in the way: the command a report
    /// offers as its `fix` lists the files, and the sentence says what
    /// lets a sync remove them or leaves them there on purpose.
    #[test]
    fn a_pending_deletion_names_the_budget_only_when_the_budget_left_it() {
        let root = |tail: &[&str]| format!("ulak {} shop", tail.join(" "));

        let over = pending_note(30, Unapplied::OverBudget, root);
        assert!(
            over.fact.contains("(over the deletion budget)"),
            "{}",
            over.fact
        );
        assert_eq!(over.command, "ulak sync --max-delete=30 shop");
        assert!(over.next.ends_with(&over.command), "{}", over.next);

        let kept = pending_note(2, Unapplied::Kept, root);
        assert!(kept.fact.starts_with("2 file(s) the project no longer has"));
        assert!(
            kept.fact.contains("did not confirm removing them"),
            "{}",
            kept.fact
        );
        assert_eq!(kept.command, "ulak sync --dry-run shop");
        for said in [&kept.fact, &kept.next, &kept.command] {
            assert!(!said.contains("--max-delete"), "{said}");
            assert!(!said.contains("(over the deletion budget)"), "{said}");
        }
        assert!(kept.next.contains("run: ulak sync shop"), "{}", kept.next);
        assert!(kept.next.contains("[sync] protect"), "{}", kept.next);
    }

    /// A removal round reports why its files are still there, in the
    /// report the service reads and in the record `status` reads: both
    /// removal sites and the over-budget door are pinned on the source,
    /// since each needs a server to reach.
    #[test]
    fn every_site_that_leaves_a_deletion_pending_says_why() {
        let mine = include_str!("sync.rs");
        let code = &mine[..mine.find("\n#[cfg(test)]").expect("the tests")];
        let body_of = |head: &str| {
            let at = code.find(head).expect(head);
            &code[at..][..code[at..].find("\n}\n").expect("it ends")]
        };
        let push = body_of("\nfn push(");
        assert!(push.contains("report.pending_why = Unapplied::OverBudget;"));
        assert!(
            push.contains("record_pending_deletions(&state, removal.kept_files, Unapplied::Kept)")
        );
        let at = |needle: &str| {
            push.find(needle)
                .unwrap_or_else(|| panic!("lost `{needle}`"))
        };
        assert!(
            at("report.pending_deletions = removal.kept_files;")
                < at("report.pending_why = Unapplied::Kept;")
        );
        let warm = body_of("\nfn reconcile_structure(");
        assert!(warm.contains("report.pending_why = Unapplied::Kept;"));
        assert!(warm.contains("session.pending_why = report.pending_why;"));
        // A warm turn repeats what the session last learned, reason included.
        assert_eq!(
            code.matches("pending_why: session.pending_why").count()
                + code
                    .matches("report.pending_why = session.pending_why")
                    .count(),
            2
        );
    }

    /// The quiet warm turn — no local change, no server notice — is the
    /// tick the service runs most. It must keep reporting what the last
    /// survey held, or the note would clear itself on the next tick while
    /// both copies still differ.
    #[test]
    fn a_quiet_warm_turn_keeps_reporting_the_held_conflicts() {
        let local = tempfile::tempdir().unwrap();
        let (project, mut ssh) = helper_project(local.path());
        ssh.offline();
        let held: std::collections::BTreeSet<String> =
            ["a.rs", "web/b.ts"].map(String::from).into_iter().collect();
        let mut session = Session {
            conflicts: held.clone(),
            pending_deletions: 2,
            pending_why: Unapplied::Kept,
            ..Session::default()
        };
        let report = pull_changes(
            &project,
            &inventory_footprint(local.path()),
            &ssh,
            &SyncOptions {
                dry_run: false,
                max_delete_override: None,
                quiet: true,
                over_budget: OverBudget::Report,
            },
            &mut session,
        )
        .expect("nothing to exchange, so nothing to reach the server for");
        assert_eq!(report.conflicts, ["a.rs", "web/b.ts"]);
        assert_eq!(report.pending_deletions, 2);
        assert_eq!(report.pending_why, Unapplied::Kept, "with their reason");
        assert_eq!(session.conflicts, held, "the session keeps them too");
    }

    #[test]
    fn a_warm_send_settles_only_the_conflicts_it_sent() {
        let anchor = PathBuf::from("/w/repo");
        let mut session = Session {
            conflicts: ["a.rs", "dir/b.rs", "c.rs"]
                .map(String::from)
                .into_iter()
                .collect(),
            ..Session::default()
        };
        let sent = [anchor.join("dir/b.rs"), anchor.join("untracked.rs")];
        settle_conflicts(&mut session, &anchor, sent.iter());
        assert_eq!(
            session.conflicts.iter().collect::<Vec<_>>(),
            ["a.rs", "c.rs"]
        );
    }

    #[test]
    fn a_save_while_the_channel_reads_never_hands_the_file_to_rsync() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (project, mut ssh) = helper_project(local.path());
        ssh.offline();
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let lp = local.path().join("new.rs");
        let rp = remote.path().join("new.rs");
        std::fs::write(&rp, b"agreed").unwrap();
        let agreed = crate::baseline::fingerprint(&rp).unwrap();
        std::fs::write(&lp, b"save 0").unwrap();
        let mut survey = one_file_survey(&project, &ssh, agreed.clone());
        survey
            .common
            .record(crate::baseline::Contents::from([("new.rs".into(), agreed)]))
            .unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = std::thread::spawn({
            let (lp, stop) = (lp.clone(), stop.clone());
            move || {
                let padding = "x".repeat(64 * 1024);
                let mut n = 0u64;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    n += 1;
                    std::fs::write(&lp, format!("save {n} {padding}")).unwrap();
                }
            }
        });
        let result = push_and_claim(
            &PathBuf::from("rsync-not-invoked"),
            &project,
            &inventory_footprint(local.path()),
            &ssh,
            &mut survey,
            &state,
            &crate::proc::Budget::new(crate::proc::RECONCILE),
            &mut Some(crate::stream::local_helper(remote.path())),
        );
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.join().unwrap();
        result.expect("a moving file is sent by the channel or held, never by rsync");
        let server = crate::baseline::fingerprint(&rp).unwrap();
        assert_eq!(survey.common.get("new.rs"), server.as_ref());
        assert_eq!(
            crate::baseline::State::load(&state, local.path())
                .unwrap()
                .get("new.rs"),
            server.as_ref(),
            "the record names what the server holds"
        );
    }

    #[test]
    fn a_warm_save_since_the_observation_waits_for_the_next_turn() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (project, mut ssh) = helper_project(local.path());
        ssh.offline();
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let fp = inventory_footprint(local.path());
        let lp = local.path().join("new.rs");
        std::fs::write(&lp, b"observed").unwrap();
        let stamp = crate::selection::Stamp::read(&lp).unwrap();
        std::fs::write(&lp, b"saved since").unwrap();
        let mut session = Session {
            stream: Some(crate::stream::local_helper(remote.path())),
            common: Some(crate::baseline::State::load(&state, local.path()).unwrap()),
            ..Session::default()
        };
        let mut changed = std::collections::BTreeMap::from([(lp.clone(), stamp)]);
        let events = transfer_changed(&project, &fp, &ssh, &mut session, &mut changed).unwrap();
        assert_eq!(
            events.map(|e| e.len()),
            Some(0),
            "nothing sent, and no rsync fallback"
        );
        assert!(changed.is_empty(), "not observed");
        assert!(session.deferred.contains(&lp), "read again next turn");
        assert!(!remote.path().join("new.rs").exists());
    }

    #[test]
    fn a_retry_whose_receipt_is_lost_again_is_recorded_too() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (project, mut ssh) = helper_project(local.path());
        ssh.offline();
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let lp = local.path().join("new.rs");
        let rp = remote.path().join("new.rs");
        for bytes in [b"first upload".as_slice(), b"second upload".as_slice()] {
            std::fs::write(&lp, bytes).unwrap();
            let surveyed = crate::baseline::fingerprint(&rp).unwrap();
            let mut survey = one_file_survey(&project, &ssh, surveyed);
            let result = push_and_claim(
                &PathBuf::from("rsync-not-invoked"),
                &project,
                &inventory_footprint(local.path()),
                &ssh,
                &mut survey,
                &state,
                &crate::proc::Budget::new(crate::proc::RECONCILE),
                &mut Some(crate::stream::local_helper_losing_receipts(remote.path())),
            );
            assert!(result.is_err());
            assert_eq!(std::fs::read(&rp).unwrap(), bytes, "the helper applied it");
        }
        std::fs::remove_file(&lp).unwrap();
        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        let remote_view = crate::baseline::Contents::from([(
            "new.rs".into(),
            crate::baseline::fingerprint(&rp).unwrap(),
        )]);
        let doomed = ledger::doomed(&state, local.path(), &[]);
        let kept =
            retire_never_landed(&state, local.path(), &mut common, &remote_view, doomed).unwrap();
        assert_eq!(kept, ["new.rs"], "the second upload is ulak's to delete");
        let unclaimed = crate::selection::unclaimed(
            b"new.rs\0",
            &ledger::synced_files(&state),
            &crate::selection::Excludes::new([]),
        )
        .unwrap();
        assert!(unclaimed.is_empty(), "and never a pull candidate");
    }

    #[test]
    fn an_unconfirmed_send_the_server_never_received_dooms_nothing() {
        let a = "f:420:aa".to_string();
        let b = "f:420:bb".to_string();
        let sent = std::collections::BTreeSet::from([a.clone()]);
        let both = std::collections::BTreeSet::from([a.clone(), b.clone()]);
        assert!(never_landed(None, Some(&sent), Some(&b)));
        assert!(
            !never_landed(None, Some(&sent), Some(&a)),
            "ours: deletable"
        );
        assert!(
            !never_landed(None, Some(&both), Some(&b)),
            "any attempt is ours"
        );
        assert!(
            !never_landed(None, Some(&sent), None),
            "gone: nothing to protect"
        );
        assert!(
            !never_landed(None, None, Some(&b)),
            "no send on record: the ledger's word"
        );
        assert!(
            !never_landed(Some(&b), Some(&sent), Some(&b)),
            "agreement outranks a guess"
        );

        let local = tempfile::tempdir().unwrap();
        let (project, ssh) = helper_project(local.path());
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        ledger::store(&state, local.path(), &[b"theirs.rs".to_vec()], &[], &[]);
        common
            .record_unconfirmed(std::collections::BTreeMap::from([(
                "theirs.rs".to_string(),
                a.clone(),
            )]))
            .unwrap();
        let remote_view =
            crate::baseline::Contents::from([("theirs.rs".to_string(), Some(b.clone()))]);
        let doomed = ledger::doomed(&state, local.path(), &[]);
        assert_eq!(doomed, ["theirs.rs"], "the claim dooms it until judged");
        let kept =
            retire_never_landed(&state, local.path(), &mut common, &remote_view, doomed).unwrap();
        assert!(kept.is_empty(), "the server's own file is never deleted");
        assert!(
            ledger::doomed(&state, local.path(), &[]).is_empty(),
            "claim retired"
        );
        assert!(
            common.unconfirmed("theirs.rs").is_none(),
            "and the send settled"
        );
    }

    #[test]
    fn a_refused_create_leaves_no_claim_that_could_doom_the_servers_file() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (mut project, ssh) = helper_project(local.path());
        project.config.sync.no_history = crate::config::NoHistory::Hold;
        let rel = "file.rs";
        let rp = remote.path().join(rel);
        std::fs::write(&rp, b"server's own file").unwrap();
        let lp = local.path().join(rel);
        std::fs::write(&lp, b"local edit").unwrap();
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        let mut session = Session {
            stream: Some(crate::stream::local_helper(remote.path())),
            ..Session::default()
        };
        let fp = inventory_footprint(local.path());
        let observed = std::collections::BTreeMap::from([(
            lp.clone(),
            crate::selection::Stamp::read(&lp).unwrap(),
        )]);
        let result = stream_structure(
            &project,
            &fp,
            &ssh,
            &mut session,
            &mut common,
            &state,
            &[rel.as_bytes().to_vec()],
            &[],
            &observed,
            true,
        );
        assert!(
            result.is_err(),
            "the create is refused: the server holds different bytes"
        );
        assert_eq!(std::fs::read(&rp).unwrap(), b"server's own file");
        assert!(common.get(rel).is_none());
        std::fs::remove_file(&lp).unwrap();
        let doomed = ledger::doomed(&state, local.path(), &[]);
        assert!(
            !doomed.contains(&rel.to_string()),
            "a claim the exchange never honoured must not survive it: {doomed:?}"
        );
    }

    #[test]
    fn a_doomed_row_the_ssh_user_cannot_read_goes_to_the_rsync_fallback_not_a_dead_channel() {
        use std::os::unix::fs::PermissionsExt;
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (project, ssh) = helper_project(local.path());
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let fp = inventory_footprint(local.path());
        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        let locked = remote.path().join("master.key");
        std::fs::write(&locked, b"agreed").unwrap();
        common
            .record(crate::baseline::Contents::from([(
                "master.key".into(),
                crate::baseline::fingerprint(&locked).unwrap(),
            )]))
            .unwrap();
        ledger::store(&state, local.path(), &[b"master.key".to_vec()], &[], &[]);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let mut session = Session {
            stream: Some(crate::stream::local_helper(remote.path())),
            ..Session::default()
        };
        let answer = stream_structure(
            &project,
            &fp,
            &ssh,
            &mut session,
            &mut common,
            &state,
            &[],
            &["master.key".to_string()],
            &Default::default(),
            true,
        );
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            matches!(answer, Ok(Structure::Rsync)),
            "the row goes to the rsync fallback, not an error"
        );
        assert!(session.stream.is_some(), "the channel survives");
        assert_eq!(std::fs::read(&locked).unwrap(), b"agreed");
        assert_eq!(ledger::doomed(&state, local.path(), &[]), ["master.key"]);
    }

    #[test]
    fn a_deleted_file_the_server_changed_comes_back_instead_of_stopping_the_sync() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (project, ssh) = helper_project(local.path());
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let fp = inventory_footprint(local.path());
        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        let mut agreed = crate::baseline::Contents::new();
        for name in ["edited.rs", "untouched.rs"] {
            let rp = remote.path().join(name);
            std::fs::write(&rp, b"agreed").unwrap();
            agreed.insert(name.into(), crate::baseline::fingerprint(&rp).unwrap());
            ledger::store(&state, local.path(), &[name.as_bytes().to_vec()], &[], &[]);
        }
        common.record(agreed).unwrap();
        let edited = remote.path().join("edited.rs");
        std::fs::write(&edited, b"server edit").unwrap();
        let mut session = Session {
            stream: Some(crate::stream::local_helper(remote.path())),
            ..Session::default()
        };
        let mut unlink = |common: &mut crate::baseline::State, name: &str| {
            stream_structure(
                &project,
                &fp,
                &ssh,
                &mut session,
                common,
                &state,
                &[],
                &[name.to_string()],
                &Default::default(),
                true,
            )
            .unwrap()
        };

        let applied = unlink(&mut common, "untouched.rs");
        assert!(matches!(applied, Structure::Applied(ref r) if r.deleted == 1));
        assert!(!remote.path().join("untouched.rs").exists());
        let refused = unlink(&mut common, "edited.rs");
        assert!(matches!(refused, Structure::Full));
        assert_eq!(std::fs::read(&edited).unwrap(), b"server edit");
        let doomed = ledger::doomed(&state, local.path(), &[]);
        assert_eq!(doomed, ["edited.rs"]);

        common
            .record_unconfirmed(std::collections::BTreeMap::from([(
                "edited.rs".into(),
                "f:420:lost".into(),
            )]))
            .unwrap();
        assert!(common.unconfirmed("edited.rs").is_some());
        let remote_view = crate::baseline::Contents::from([(
            "edited.rs".into(),
            crate::baseline::fingerprint(&edited).unwrap(),
        )]);
        let doomed = retire_moved(&state, local.path(), &mut common, &remote_view, doomed).unwrap();
        assert!(doomed.is_empty(), "the server's edit is never deleted");
        assert!(
            crate::baseline::State::load(&state, local.path())
                .unwrap()
                .returning("edited.rs"),
            "and it is marked for the pull that lands it, whichever that is"
        );
        assert_eq!(std::fs::read(&edited).unwrap(), b"server edit");
        assert!(
            ledger::doomed(&state, local.path(), &[]).is_empty(),
            "the claim is retired"
        );
        assert!(
            common.unconfirmed("edited.rs").is_none(),
            "and any unconfirmed send under the name settled"
        );
        let unclaimed = crate::selection::unclaimed(
            b"edited.rs\0",
            &ledger::synced_files(&state),
            &crate::selection::Excludes::new([]),
        )
        .unwrap();
        assert_eq!(
            unclaimed,
            [b"edited.rs".to_vec()],
            "the pull's creating pass brings the server's copy home"
        );

        let mine = include_str!("sync.rs");
        let at = mine.find("\nfn push(").expect("the full push");
        let body = &mine[at..][..mine[at..].find("\n}\n").expect("it ends")];
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("the full push lost `{needle}`"))
        };
        for later in [
            "budget.allows(",
            "report.pending_deletions = doomed.len()",
            "confirm_deletions(",
            "ui::dim(&format!(\"- {p}\"))",
            "delete_remote(",
        ] {
            assert!(
                at("judge_doomed(") < at(later),
                "the full push must judge the rows before `{later}`"
            );
        }
        assert!(!body.contains("content_conflict("));
        let at = mine.find("\nfn judge_doomed(").expect("the judgement");
        let judge = &mine[at..][..mine[at..].find("\n}\n").expect("it ends")];
        for judged in ["retire_never_landed(", "retire_moved("] {
            assert!(judge.contains(judged), "the judgement lost `{judged}`");
        }
    }

    #[test]
    fn a_returning_file_any_later_pull_lands_is_claimed_again_so_a_second_deletion_goes_through() {
        let local = tempfile::tempdir().unwrap();
        let (project, ssh) = helper_project(local.path());
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        let (a, b) = ("f:420:a".to_string(), "f:420:b".to_string());
        let mut agreed = crate::baseline::Contents::new();
        for name in ["edited.rs", "held.rs"] {
            ledger::store(&state, local.path(), &[name.as_bytes().to_vec()], &[], &[]);
            agreed.insert(name.into(), Some(a.clone()));
        }
        common.record(agreed).unwrap();
        let remote = crate::baseline::Contents::from([
            ("edited.rs".into(), Some(b.clone())),
            ("held.rs".into(), Some(b.clone())),
        ]);
        let doomed = ledger::doomed(&state, local.path(), &[]);
        let doomed = retire_moved(&state, local.path(), &mut common, &remote, doomed).unwrap();
        assert!(doomed.is_empty());
        drop(common);

        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        let created = [
            Event::Push("edited.rs".into()),
            Event::Push("theirs.rs".into()),
            Event::Push("dir/".into()),
        ];
        let landed = landed_back(&common, &created);
        assert_eq!(landed, ["edited.rs"], "only a returning name that landed");
        common
            .record(crate::baseline::Contents::from([(
                "edited.rs".into(),
                Some(b.clone()),
            )]))
            .unwrap();
        claim_returned(&state, local.path(), &mut common, &landed).unwrap();
        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        assert!(!common.returning("edited.rs"), "its return ended");
        assert!(
            common.returning("held.rs"),
            "one that did not land stays marked"
        );
        let unclaimed = crate::selection::unclaimed(
            b"edited.rs\0held.rs\0theirs.rs\0",
            &ledger::synced_files(&state),
            &crate::selection::Excludes::new([]),
        )
        .unwrap();
        assert_eq!(
            unclaimed,
            [b"held.rs".to_vec(), b"theirs.rs".to_vec()],
            "the landed file is claimed again, and nothing else is"
        );

        let doomed = ledger::doomed(&state, local.path(), &[]);
        assert_eq!(doomed, ["edited.rs"], "the claim is back");
        let doomed = retire_moved(&state, local.path(), &mut common, &remote, doomed).unwrap();
        assert_eq!(
            doomed,
            ["edited.rs"],
            "the server's copy is the one both ends agreed on"
        );

        let mine = include_str!("sync.rs");
        let body = |head: &str| {
            let at = mine.find(head).unwrap_or_else(|| panic!("{head} is gone"));
            &mine[at..][..mine[at..].find("\n}\n").expect("it ends")]
        };
        for (head, recorded) in [
            ("\nfn pull(", "survey.confirm("),
            ("\nfn pull_changes(", "remember_common("),
        ] {
            let body = body(head);
            let find = |needle: &str| {
                body.find(needle)
                    .unwrap_or_else(|| panic!("{head} lost `{needle}`"))
            };
            assert!(find("landed_back(") < find("claim_returned("), "{head}");
            assert!(
                find(recorded) < find("claim_returned("),
                "{head} claims before it records what landed"
            );
        }
        assert!(body("\npub fn pull_back(").contains("pull("));
        assert!(!body("\nfn transfer(").contains("spared"));
    }

    #[test]
    fn a_return_ends_when_the_name_is_claimed_removed_or_found_to_be_the_servers() {
        let local = tempfile::tempdir().unwrap();
        let (project, ssh) = helper_project(local.path());
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        let (a, b) = ("f:420:a".to_string(), "f:420:b".to_string());
        common
            .record(crate::baseline::Contents::from([(
                "removed.rs".into(),
                Some(a.clone()),
            )]))
            .unwrap();
        let names = ["removed.rs", "foreign.rs", "kept.rs"].map(String::from);
        common.mark_returning(&names).unwrap();

        forget_removed(&mut common, &["removed.rs".to_string()]).unwrap();
        ledger::store(&state, local.path(), &[b"foreign.rs".to_vec()], &[], &[]);
        common
            .record_unconfirmed(std::collections::BTreeMap::from([(
                "foreign.rs".to_string(),
                a.clone(),
            )]))
            .unwrap();
        let remote = crate::baseline::Contents::from([("foreign.rs".into(), Some(b.clone()))]);
        let doomed = retire_never_landed(
            &state,
            local.path(),
            &mut common,
            &remote,
            vec!["foreign.rs".to_string()],
        )
        .unwrap();
        assert!(doomed.is_empty());
        let common = crate::baseline::State::load(&state, local.path()).unwrap();
        assert!(!common.returning("removed.rs"), "removed on the server");
        assert!(!common.returning("foreign.rs"), "the server's own file");
        assert!(common.returning("kept.rs"), "nothing ended the third");

        let mine = include_str!("sync.rs");
        let code = &mine[..mine.find("\n#[cfg(test)]").expect("the tests")];
        let mut claims = 0;
        for (at, _) in code.match_indices("ledger::store(") {
            if in_a_comment(code, at) {
                continue;
            }
            let args = &code[at + "ledger::store(".len()..];
            let mut depth = 0;
            let mut commas = Vec::new();
            for (i, c) in args.char_indices() {
                match c {
                    '(' | '[' => depth += 1,
                    ')' | ']' if depth == 0 => {
                        commas.push(i);
                        break;
                    }
                    ')' | ']' => depth -= 1,
                    ',' if depth == 0 => commas.push(i),
                    _ => {}
                }
            }
            let claimed = args[commas[1] + 1..commas[2]].trim();
            if claimed == "&[]" {
                continue;
            }
            let head = enclosing_fn(code, at);
            let body = &code[head..][..code[head..].find("\n}\n").expect("it ends")];
            assert!(
                body.contains("end_return("),
                "a claim of `{claimed}` that leaves any return standing:\n{}",
                body.lines().nth(1).unwrap_or_default()
            );
            claims += 1;
        }
        assert!(claims >= 4, "expected the claim sites, found {claims}");
    }

    #[test]
    fn a_return_ends_when_the_server_is_seen_without_the_file_so_a_later_one_lands_unclaimed() {
        let local = tempfile::tempdir().unwrap();
        let server = tempfile::tempdir().unwrap();
        let (mut project, ssh) = helper_project(local.path());
        project.config.sync.protect = vec!["data".into()];
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let fp = inventory_footprint(local.path());
        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        let rp = server.path().join("gen.rs");
        std::fs::write(&rp, b"agreed").unwrap();
        common
            .record(crate::baseline::Contents::from([(
                "gen.rs".into(),
                crate::baseline::fingerprint(&rp).unwrap(),
            )]))
            .unwrap();
        ledger::store(&state, local.path(), &[b"gen.rs".to_vec()], &[], &[]);
        std::fs::write(&rp, b"server edit").unwrap();
        let remote = crate::baseline::local_remote(server.path(), &[b"gen.rs".to_vec()]).unwrap();
        let doomed = ledger::doomed(&state, local.path(), &[]);
        assert!(
            retire_moved(&state, local.path(), &mut common, &remote, doomed)
                .unwrap()
                .is_empty()
        );
        std::fs::write(local.path().join("here.rs"), b"mine").unwrap();
        common
            .mark_returning(&["data/db".into(), "here.rs".into()])
            .unwrap();
        let listed = common.returning_names();
        common.mark_returning(&["late.rs".into()]).unwrap();
        std::fs::remove_file(&rp).unwrap();
        drop(common);

        let pull_with = |returning_when_listed| {
            let script = inventory_script(
                server.path().to_str().unwrap(),
                &project.config.sync.protect,
                &fp,
                &[],
            );
            let mut sh = Command::new("sh");
            sh.arg("-s");
            let listed =
                crate::proc::run_bounded(&mut sh, Some(script.into_bytes()), crate::proc::SCRIPT)
                    .unwrap();
            assert!(listed.status.success());
            let mut survey = Survey {
                plan: walk::WalkReport {
                    excludes: vec![b".control".to_vec()],
                    ..Default::default()
                },
                local: Default::default(),
                remote: Default::default(),
                local_dirs: Default::default(),
                remote_dirs: Default::default(),
                listing: Some(listed.stdout),
                returning_when_listed,
                common: crate::baseline::State::load(&state, local.path()).unwrap(),
                cache: crate::hashcache::Cache::open(&state, local.path()),
                conflicts: Default::default(),
                overwrite: Default::default(),
            };
            let mut channel = Some(crate::stream::local_helper(server.path()));
            let budget = crate::proc::Budget::new(crate::proc::RECONCILE);
            pull(
                &project,
                &fp,
                &ssh,
                true,
                &mut survey,
                &budget,
                None,
                &mut channel,
            )
            .unwrap();
            survey.finish().unwrap();
        };
        pull_with(listed);
        let common = crate::baseline::State::load(&state, local.path()).unwrap();
        assert!(
            !common.returning("gen.rs"),
            "the server was seen without it"
        );
        for kept in ["data/db", "here.rs", "late.rs"] {
            assert!(
                common.returning(kept),
                "{kept}: the listing cannot answer it"
            );
        }

        std::fs::write(&rp, b"the server's own work").unwrap();
        pull_with(common.returning_names());
        let lp = local.path().join("gen.rs");
        assert_eq!(std::fs::read(&lp).unwrap(), b"the server's own work");
        assert!(
            !ledger::synced_files(&state).contains(&b"gen.rs".to_vec()),
            "server work lands unclaimed"
        );
        std::fs::remove_file(&lp).unwrap();
        assert!(
            ledger::doomed(&state, local.path(), &[]).is_empty(),
            "deleting it here dooms nothing on the server"
        );

        let mine = include_str!("sync.rs");
        let at = mine.find("\nfn pull_changes(").expect("the warm pull");
        let body = &mine[at..][..mine[at..].find("\n}\n").expect("it ends")];
        let deleted = body
            .find("if notice.deleted {")
            .expect("the deletion notice");
        let skipped = deleted + body[deleted..].find("continue;").expect("it moves on");
        assert!(
            body[deleted..skipped].contains(".end_return("),
            "a deletion notice for a returning file must end its return"
        );
    }

    #[test]
    fn a_deletion_confirmed_at_the_prompt_is_judged_again_right_before_the_removal() {
        let local = tempfile::tempdir().unwrap();
        let server = tempfile::tempdir().unwrap();
        let (project, ssh) = helper_project(local.path());
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        let mut agreed = crate::baseline::Contents::new();
        for name in ["migration.py", "old.py"] {
            let rp = server.path().join(name);
            std::fs::write(&rp, b"agreed").unwrap();
            agreed.insert(name.into(), crate::baseline::fingerprint(&rp).unwrap());
            ledger::store(&state, local.path(), &[name.as_bytes().to_vec()], &[], &[]);
        }
        common.record(agreed).unwrap();
        let judged = |common: &mut crate::baseline::State, doomed: Vec<String>| {
            let copies = crate::baseline::local_verdicts(server.path(), &doomed).unwrap();
            judge_doomed(&state, local.path(), local.path(), common, &copies, doomed).unwrap()
        };

        let doomed = judged(&mut common, ledger::doomed(&state, local.path(), &[]));
        assert_eq!(doomed, ["migration.py", "old.py"]);
        std::fs::write(server.path().join("migration.py"), b"regenerated").unwrap();
        let doomed = judged(&mut common, doomed);
        assert_eq!(doomed, ["old.py"], "the regenerated file is not removed");
        assert!(common.returning("migration.py"));
        assert_eq!(
            ledger::doomed(&state, local.path(), &[]),
            ["old.py"],
            "and its claim is retired"
        );

        let mine = include_str!("sync.rs");
        let at = mine.find("\nfn push(").expect("the full push");
        let body = &mine[at..][..mine[at..].find("\n}\n").expect("it ends")];
        let prompt = body.find("confirm_deletions(").expect("the prompt");
        let again = body[prompt..]
            .find("judge_doomed(")
            .map(|i| prompt + i)
            .expect("a confirmed list is judged again");
        assert!(again < body.find("delete_remote(").expect("the removal"));
    }

    #[test]
    fn a_restructured_row_is_untracked_an_unreadable_one_is_held_and_the_rest_are_deleted() {
        use std::os::unix::fs::PermissionsExt;
        let local = tempfile::tempdir().unwrap();
        let server = tempfile::tempdir().unwrap();
        let volume = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let (project, ssh) = helper_project(local.path());
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let fp = inventory_footprint(local.path());
        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        let rp = |name: &str| server.path().join(name);
        let rows = [
            "busy.bin",
            "data/a.txt",
            "edited.txt",
            "gone.txt",
            "locked.key",
            "pipe",
            "plain/b.txt",
        ];
        for name in ["edited.txt", "gone.txt"] {
            std::fs::write(rp(name), b"agreed").unwrap();
        }
        let agreed = crate::baseline::fingerprint(&rp("gone.txt")).unwrap();
        for name in rows {
            ledger::store(&state, local.path(), &[name.as_bytes().to_vec()], &[], &[]);
            common
                .record(crate::baseline::Contents::from([(
                    name.to_string(),
                    agreed.clone(),
                )]))
                .unwrap();
        }
        ledger::store(
            &state,
            local.path(),
            &[b"data/".to_vec(), b"data/cache/".to_vec()],
            &[],
            &[],
        );
        std::fs::write(volume.path().join("a.txt"), b"volume data").unwrap();
        std::fs::create_dir(volume.path().join("cache")).unwrap();
        std::os::unix::fs::symlink(volume.path(), rp("data")).unwrap();
        std::fs::write(rp("plain"), b"a file now").unwrap();
        let fifo = std::process::Command::new("mkfifo")
            .arg(rp("pipe"))
            .status()
            .expect("mkfifo, from coreutils, to make a FIFO on the test server");
        assert!(fifo.success(), "mkfifo failed");
        std::fs::write(
            rp("busy.bin"),
            format!("{} generated", crate::baseline::REWRITTEN),
        )
        .unwrap();
        std::fs::write(rp("locked.key"), b"the server's own key").unwrap();
        std::fs::set_permissions(rp("locked.key"), std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(
            std::fs::File::open(rp("locked.key")).is_err(),
            "a mode-000 file is readable here: run the tests as a user other than root"
        );
        std::fs::write(rp("edited.txt"), b"server edit").unwrap();
        let doomed = ledger::doomed(&state, local.path(), &[]);
        assert_eq!(doomed, rows);
        let doomed_dirs = ledger::doomed_dirs(&state, local.path());
        assert_eq!(doomed_dirs, ["data/cache", "data"]);

        let copies = crate::baseline::local_verdicts_after(
            &crate::baseline::rewritten_while_read(&rp("busy.bin")),
            server.path(),
            &doomed,
        )
        .unwrap();
        let restructured = ["data/a.txt", "pipe", "plain/b.txt"].map(String::from);
        let held = ["busy.bin", "locked.key"].map(String::from);
        assert_eq!(
            copies.structural.keys().collect::<Vec<_>>(),
            restructured.iter().collect::<Vec<_>>()
        );
        assert_eq!(
            copies.held.keys().collect::<Vec<_>>(),
            held.iter().collect::<Vec<_>>()
        );

        let DeletionPreview {
            delete: deleted,
            home: back,
            kept,
        } = preview_deletions(doomed.clone(), &common, &copies);
        assert_eq!(deleted, ["gone.txt"]);
        assert_eq!(back, ["edited.txt"], "the server's edit comes home");
        let kept_as = |row: &str, why: &str| {
            kept.iter()
                .any(|l| l.starts_with(&format!("kept: {row} ")) && l.contains(why))
        };
        for row in &restructured {
            assert!(
                kept_as(row, "changed the structure of its path"),
                "{row}: {kept:?}"
            );
        }
        for row in &held {
            assert!(kept_as(row, "cannot be read right now"), "{row}: {kept:?}");
        }
        assert!(kept_as("edited.txt", "changed on the server"), "{kept:?}");
        assert_eq!(
            ledger::doomed(&state, local.path(), &[]),
            rows,
            "a preview retires nothing"
        );

        let warning = restructured_warning(&copies, &restructured);
        for needed in [
            "data/a.txt (data is a symlink)",
            "pipe (pipe is a special file)",
            "plain/b.txt (plain is a file)",
            "stopped tracking them",
        ] {
            assert!(warning.contains(needed), "lost {needed:?}: {warning}");
        }
        let warning =
            held_warning(&copies, &held, str::to_string).expect("the held rows are named");
        for needed in [
            "busy.bin (it changed while it was read)",
            "locked.key (the SSH user may not read it)",
            "the next sync tries again",
            "if the server owns locked.key, add it to [sync] protect in ulak.toml",
        ] {
            assert!(warning.contains(needed), "lost {needed:?}: {warning}");
        }
        let warning =
            held_warning(&copies, &held[..1], str::to_string).expect("the held row is named");
        assert!(!warning.contains("protect"), "{warning}");
        assert!(held_warning(&copies, &[], str::to_string).is_none());
        let warning = held_warning(&copies, &held, |rel| format!("../web/{rel}"))
            .expect("the held rows are named");
        assert!(
            warning.contains("if the server owns ../web/locked.key, add it to [sync] protect"),
            "{warning}"
        );

        let doomed = judge_doomed(
            &state,
            local.path(),
            local.path(),
            &mut common,
            &copies,
            doomed,
        )
        .unwrap();
        assert_eq!(doomed, ["gone.txt"], "the unrelated row is still deleted");
        assert_eq!(
            ledger::doomed(&state, local.path(), &[]),
            ["busy.bin", "gone.txt", "locked.key"],
            "the restructured rows are no longer tracked, and the held ones still are"
        );
        let reloaded = crate::baseline::State::load(&state, local.path()).unwrap();
        for row in restructured.iter().chain(&held) {
            assert!(!reloaded.returning(row), "{row}: nothing is coming back");
        }
        assert!(
            reloaded.returning("edited.txt"),
            "the server's edit comes back"
        );

        let script = inventory_script(server.path().to_str().unwrap(), &[], &fp, &[]);
        let mut sh = Command::new("sh");
        sh.arg("-s");
        let listed =
            crate::proc::run_bounded(&mut sh, Some(script.into_bytes()), crate::proc::SCRIPT)
                .unwrap();
        assert!(listed.status.success());
        let candidates = crate::selection::unclaimed(
            &listed.stdout,
            &ledger::synced_files(&state),
            &crate::selection::Excludes::new([]),
        )
        .unwrap();
        for row in &held {
            assert!(
                !candidates.contains(&row.as_bytes().to_vec()),
                "{row} is offered to the creating pass"
            );
        }
        for own in ["edited.txt", "plain"] {
            assert!(
                candidates.contains(&own.as_bytes().to_vec()),
                "{own}: the server's own file is not offered"
            );
        }

        let doomed_dirs = spare_dirs_above(doomed_dirs, &copies);
        assert_eq!(doomed_dirs, ["data/cache"]);
        let out = run_removal(server.path(), home.path(), &["gone.txt"], &["data/cache"]);
        assert!(out.contains("DELETED 1"), "{out}");
        assert!(!rp("gone.txt").exists());
        assert_eq!(
            std::fs::read(volume.path().join("a.txt")).unwrap(),
            b"volume data",
            "nothing is deleted through the symlink"
        );
        assert!(
            volume.path().join("cache").is_dir(),
            "no directory is removed through the symlink: {out}"
        );
        let removal = parse_removal(&out, &doomed, &["data/cache".to_string()]);
        assert!(removal.dirs.is_empty(), "the directory row stays claimed");
        assert_eq!(std::fs::read(rp("plain")).unwrap(), b"a file now");
        assert_eq!(std::fs::read(rp("edited.txt")).unwrap(), b"server edit");
        for row in ["busy.bin", "locked.key", "pipe"] {
            assert!(rp(row).exists(), "{row} was removed");
        }

        let mine = include_str!("sync.rs");
        let at = mine.find("\nfn push(").expect("the full push");
        let body = &mine[at..][..mine[at..].find("\n}\n").expect("it ends")];
        let judged = body.matches("judge_doomed(").count();
        assert_eq!(judged, 2, "both judgements");
        assert_eq!(
            body.matches("read_doomed(ssh, project, &doomed, deadline)?")
                .count(),
            judged,
            "every judgement reads the rows first, and stops on a failed read"
        );
        assert_eq!(
            body.matches("doomed_dirs = spare_dirs_above(doomed_dirs, &copies);")
                .count(),
            judged,
            "every judgement spares the directories above what it left alone"
        );
        assert!(body.rfind("spare_dirs_above(").unwrap() < body.find("delete_remote(").unwrap());
        let at = mine.find("\nfn judge_doomed(").expect("the judgement");
        let judge = &mine[at..][..mine[at..].find("\n}\n").expect("it ends")];
        assert!(
            judge
                .find("set_aside(")
                .expect("unjudged rows are set aside")
                < judge
                    .find("retire_never_landed(")
                    .expect("then the rest are judged")
        );
    }

    #[test]
    fn more_than_64_rows_under_a_restructured_parent_no_longer_stop_the_sync() {
        let local = tempfile::tempdir().unwrap();
        let server = tempfile::tempdir().unwrap();
        let volume = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let (project, ssh) = helper_project(local.path());
        let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
        let state = project.state_key(&ssh.dest);
        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        let under: Vec<String> = (0..100).map(|i| format!("data/{i:03}.txt")).collect();
        for row in &under {
            std::fs::write(volume.path().join(&row[5..]), b"volume data").unwrap();
        }
        std::os::unix::fs::symlink(volume.path(), server.path().join("data")).unwrap();
        std::fs::write(server.path().join("gone.txt"), b"agreed").unwrap();
        let rows: Vec<Vec<u8>> = under
            .iter()
            .map(String::as_str)
            .chain(["gone.txt"])
            .map(|p| p.as_bytes().to_vec())
            .collect();
        ledger::store(&state, local.path(), &rows, &[], &[]);
        let doomed = ledger::doomed(&state, local.path(), &[]);
        assert_eq!(doomed.len(), 101);

        let copies = crate::baseline::local_verdicts(server.path(), &doomed).unwrap();
        assert_eq!(copies.structural.len(), 100);
        let doomed = judge_doomed(
            &state,
            local.path(),
            local.path(),
            &mut common,
            &copies,
            doomed,
        )
        .unwrap();
        assert_eq!(doomed, ["gone.txt"]);
        assert_eq!(ledger::doomed(&state, local.path(), &[]), ["gone.txt"]);
        let out = run_removal(server.path(), home.path(), &["gone.txt"], &[]);
        assert!(out.contains("DELETED 1"), "{out}");
        assert_eq!(std::fs::read_dir(volume.path()).unwrap().count(), 100);

        let mine = include_str!("sync.rs");
        let at = mine.find("\nfn read_doomed(").expect("the doomed read");
        let body = &mine[at..][..mine[at..].find("\n}\n").expect("it ends")];
        assert_eq!(body.matches("crate::baseline::verdicts(").count(), 1);
        assert!(!body.contains("for ") && !body.contains("loop"), "{body}");
    }

    #[test]
    fn a_directory_above_a_row_left_alone_is_spared_that_round() {
        let copies = crate::baseline::Copies {
            structural: std::collections::BTreeMap::from([(
                "data/cache/a.txt".to_string(),
                "data is a symlink".to_string(),
            )]),
            held: std::collections::BTreeMap::from([(
                "keep/k".to_string(),
                crate::baseline::Held::default(),
            )]),
            ..Default::default()
        };
        let dirs = ["data/cache", "data", "datax", "keep", "other"].map(String::from);
        assert_eq!(spare_dirs_above(dirs.to_vec(), &copies), ["datax", "other"]);
        assert_eq!(
            spare_dirs_above(dirs.to_vec(), &Default::default()),
            dirs,
            "nothing left alone spares nothing"
        );
    }

    #[test]
    fn a_path_protected_after_it_was_claimed_is_never_doomed() {
        let local = tempfile::tempdir().unwrap();
        let (mut project, ssh) = helper_project(local.path());
        let state = project.state_key(&ssh.dest);
        ledger::store(
            &state,
            local.path(),
            &[
                b"config/".to_vec(),
                b"config/master.key".to_vec(),
                b"gone.txt".to_vec(),
            ],
            &[],
            &[],
        );
        assert_eq!(
            doomed_files(&project, &state, local.path(), &[]),
            ["config/master.key", "gone.txt"]
        );
        assert_eq!(
            doomed_directories(&project, &state, local.path()),
            ["config"]
        );
        project.config.sync.protect = vec!["/config/".into()];
        assert_eq!(
            doomed_files(&project, &state, local.path(), &[]),
            ["gone.txt"]
        );
        assert!(doomed_directories(&project, &state, local.path()).is_empty());

        let mine = include_str!("sync.rs");
        let code = &mine[..mine.find("\n#[cfg(test)]").expect("the tests")];
        let mut asked = 0;
        for (needle, owner) in [
            ("ledger::doomed(", "fn doomed_files("),
            ("ledger::doomed_dirs(", "fn doomed_directories("),
        ] {
            for (at, _) in code.match_indices(needle) {
                if in_a_comment(code, at) {
                    continue;
                }
                let head = enclosing_fn(code, at);
                assert!(
                    code[head..].trim_start().starts_with(owner),
                    "`{needle}` outside `{owner}`: {}",
                    line_at(code, at)
                );
                asked += 1;
            }
        }
        assert_eq!(asked, 2);
    }

    #[test]
    fn a_lost_replace_of_a_claim_with_no_agreed_content_stays_the_ledgers_word() {
        let local = tempfile::tempdir().unwrap();
        let (project, ssh) = helper_project(local.path());
        let state = project.state_key(&ssh.dest);
        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        let (a, l) = ("f:420:a".to_string(), "f:420:l".to_string());
        common
            .record(crate::baseline::Contents::from([(
                "agreed.rs".into(),
                Some(a.clone()),
            )]))
            .unwrap();
        let accepted = crate::baseline::Contents::from([
            ("agreed.rs".into(), Some(l.clone())),
            ("unagreed.rs".into(), Some(l.clone())),
            ("unlinked.rs".into(), None),
        ]);
        assert_eq!(
            attempted(&common, &accepted),
            std::collections::BTreeMap::from([("agreed.rs".to_string(), l.clone())])
        );
        drop((local, common));

        for path in ["transfer_changed", "stream_structure", "push_and_claim"] {
            let local = tempfile::tempdir().unwrap();
            let remote = tempfile::tempdir().unwrap();
            let (project, mut ssh) = helper_project(local.path());
            ssh.offline();
            let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
            let state = project.state_key(&ssh.dest);
            let fp = inventory_footprint(local.path());
            let (lp, rp) = (
                local.path().join("config.yml"),
                remote.path().join("config.yml"),
            );
            std::fs::write(&rp, b"server copy").unwrap();
            let server = crate::baseline::fingerprint(&rp).unwrap();
            ledger::store(&state, local.path(), &[b"config.yml".to_vec()], &[], &[]);
            std::fs::write(&lp, b"local copy").unwrap();
            let stamp = crate::selection::Stamp::read(&lp).unwrap();
            let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
            let losing = || crate::stream::local_helper_losing_receipts(remote.path());
            let failed = match path {
                "transfer_changed" => {
                    let mut session = Session {
                        stream: Some(losing()),
                        common: Some(common),
                        ..Session::default()
                    };
                    let mut changed = std::collections::BTreeMap::from([(lp.clone(), stamp)]);
                    transfer_changed(&project, &fp, &ssh, &mut session, &mut changed).is_err()
                }
                "stream_structure" => {
                    let mut session = Session {
                        stream: Some(losing()),
                        owned: std::collections::BTreeSet::from([lp.clone()]),
                        ..Session::default()
                    };
                    let observed = std::collections::BTreeMap::from([(lp.clone(), stamp)]);
                    stream_structure(
                        &project,
                        &fp,
                        &ssh,
                        &mut session,
                        &mut common,
                        &state,
                        &[b"config.yml".to_vec()],
                        &[],
                        &observed,
                        true,
                    )
                    .is_err()
                }
                _ => {
                    let mut survey = Survey {
                        plan: walk::WalkReport {
                            kept: vec![b"config.yml".to_vec()],
                            ..Default::default()
                        },
                        local: crate::baseline::Contents::from([(
                            "config.yml".into(),
                            crate::baseline::fingerprint(&lp).unwrap(),
                        )]),
                        remote: crate::baseline::Contents::from([(
                            "config.yml".into(),
                            server.clone(),
                        )]),
                        local_dirs: Default::default(),
                        remote_dirs: Default::default(),
                        listing: None,
                        returning_when_listed: Default::default(),
                        common,
                        cache: crate::hashcache::Cache::open(&state, local.path()),
                        conflicts: Default::default(),
                        overwrite: Default::default(),
                    };
                    let failed = push_and_claim(
                        &PathBuf::from("rsync-not-invoked"),
                        &project,
                        &fp,
                        &ssh,
                        &mut survey,
                        &state,
                        &crate::proc::Budget::new(crate::proc::RECONCILE),
                        &mut Some(losing()),
                    )
                    .is_err();
                    std::fs::write(&rp, b"server copy").unwrap();
                    failed
                }
            };
            assert!(failed, "{path}: no receipt is an error");
            assert_eq!(std::fs::read(&rp).unwrap(), b"server copy", "{path}");
            let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
            assert!(
                common.unconfirmed("config.yml").is_none(),
                "{path}: a replace under no agreed content is recorded as a send"
            );
            std::fs::remove_file(&lp).unwrap();
            let doomed = ledger::doomed(&state, local.path(), &[]);
            let remote_view = crate::baseline::Contents::from([("config.yml".into(), server)]);
            let kept = retire_never_landed(&state, local.path(), &mut common, &remote_view, doomed)
                .unwrap();
            assert_eq!(kept, ["config.yml"], "{path}");
        }
    }

    #[test]
    fn the_warm_rsync_fallback_judges_its_doomed_rows_after_the_upload_and_before_the_removal() {
        let mine = include_str!("sync.rs");
        let at = mine
            .find("\nfn reconcile_structure(")
            .expect("the warm structural path");
        let body = &mine[at..][..mine[at..].find("\n}\n").expect("it ends")];
        let code = |needle: &str| {
            body.match_indices(needle)
                .map(|(i, _)| i)
                .find(|i| !in_a_comment(body, *i))
                .unwrap_or_else(|| panic!("the warm structural path lost `{needle}`"))
        };
        let pushable = code("may_push(");
        let upload = code("rsync_pass_dir(");
        let remembered = code("remember_common(");
        let read = code("read_doomed(ssh, project, &doomed, &deadline)?");
        let moved = code("split_moved(");
        let aside = code("set_aside(");
        let never = code("retire_never_landed(");
        let removal = code("delete_remote(");
        assert!(
            body[..upload].contains("crate::baseline::remote(") && pushable < upload,
            "the selected files are read and checked before the upload"
        );
        for (earlier, later, what) in [
            (upload, read, "the doomed rows are read after the upload"),
            (remembered, read, "and after the upload is recorded"),
            (read, moved, "then a moved row sends the batch away"),
            (moved, aside, "before anything is written"),
            (aside, never, "the unjudged rows are left alone"),
            (never, removal, "before the removal"),
        ] {
            assert!(earlier < later, "{what}");
        }
        let stepped: Vec<usize> = body[read..removal]
            .match_indices("return Ok(None)")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            stepped.len(),
            1,
            "a moved row must send the batch to the full reconcile, not merely be noticed"
        );
    }

    #[test]
    fn a_removal_the_server_confirmed_leaves_no_agreed_content_behind() {
        let local = tempfile::tempdir().unwrap();
        let (project, ssh) = helper_project(local.path());
        let state = project.state_key(&ssh.dest);
        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        let (a, c) = ("f:420:a".to_string(), "f:420:c".to_string());
        common
            .record(crate::baseline::Contents::from([
                ("f.rs".into(), Some(a.clone())),
                ("other.rs".into(), Some(a.clone())),
            ]))
            .unwrap();
        common
            .record_unconfirmed(std::collections::BTreeMap::from([(
                "g.rs".to_string(),
                c.clone(),
            )]))
            .unwrap();
        let removed = ["f.rs", "g.rs", "never.rs"].map(String::from);
        forget_removed(&mut common, &removed).unwrap();
        let reloaded = crate::baseline::State::load(&state, local.path()).unwrap();
        for state in [&common, &reloaded] {
            assert!(state.get("f.rs").is_none(), "no ancestor outlives the file");
            assert!(state.unconfirmed("g.rs").is_none(), "the send is settled");
            assert_eq!(state.get("other.rs"), Some(&a), "the rest stands");
            assert!(
                !state.entries.contains_key("never.rs"),
                "a name with nothing on record gains nothing"
            );
        }

        let mine = include_str!("sync.rs");
        for head in ["\nfn push(", "\nfn reconcile_structure("] {
            let at = mine.find(head).expect("a removal round");
            let body = &mine[at..][..mine[at..].find("\n}\n").expect("it ends")];
            assert!(
                body.find("delete_remote(").expect("it removes")
                    < body.find("forget_removed(").unwrap_or(0),
                "{head}: a confirmed removal must leave no agreed content behind"
            );
        }
    }

    #[test]
    fn a_replace_whose_receipt_is_lost_stays_ulaks_own_to_delete() {
        for path in ["transfer_changed", "stream_structure", "push_and_claim"] {
            let local = tempfile::tempdir().unwrap();
            let remote = tempfile::tempdir().unwrap();
            let (project, mut ssh) = helper_project(local.path());
            ssh.offline();
            let _lock = crate::lockfile::WorkspaceLock::acquire(project.workspace_id()).unwrap();
            let state = project.state_key(&ssh.dest);
            let fp = inventory_footprint(local.path());
            let (lp, rp) = (local.path().join("new.rs"), remote.path().join("new.rs"));
            std::fs::write(&rp, b"agreed").unwrap();
            let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
            common
                .record(crate::baseline::Contents::from([(
                    "new.rs".into(),
                    crate::baseline::fingerprint(&rp).unwrap(),
                )]))
                .unwrap();
            ledger::store(&state, local.path(), &[b"new.rs".to_vec()], &[], &[]);
            std::fs::write(&lp, b"local save").unwrap();
            let stamp = crate::selection::Stamp::read(&lp).unwrap();
            let losing = || crate::stream::local_helper_losing_receipts(remote.path());
            let failed = match path {
                "transfer_changed" => {
                    let mut session = Session {
                        stream: Some(losing()),
                        common: Some(common),
                        ..Session::default()
                    };
                    let mut changed = std::collections::BTreeMap::from([(lp.clone(), stamp)]);
                    transfer_changed(&project, &fp, &ssh, &mut session, &mut changed).is_err()
                }
                "stream_structure" => {
                    let mut session = Session {
                        stream: Some(losing()),
                        owned: std::collections::BTreeSet::from([lp.clone()]),
                        ..Session::default()
                    };
                    let observed = std::collections::BTreeMap::from([(lp.clone(), stamp)]);
                    stream_structure(
                        &project,
                        &fp,
                        &ssh,
                        &mut session,
                        &mut common,
                        &state,
                        &[b"new.rs".to_vec()],
                        &[],
                        &observed,
                        true,
                    )
                    .is_err()
                }
                _ => {
                    let surveyed = crate::baseline::fingerprint(&rp).unwrap();
                    let mut survey = one_file_survey(&project, &ssh, surveyed);
                    push_and_claim(
                        &PathBuf::from("rsync-not-invoked"),
                        &project,
                        &fp,
                        &ssh,
                        &mut survey,
                        &state,
                        &crate::proc::Budget::new(crate::proc::RECONCILE),
                        &mut Some(losing()),
                    )
                    .is_err()
                }
            };
            assert!(failed, "{path}: no receipt is an error");
            assert_eq!(
                std::fs::read(&rp).unwrap(),
                b"local save",
                "{path}: the helper applied the replace before its receipt was lost"
            );
            std::fs::remove_file(&lp).unwrap();
            let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
            let server = crate::baseline::fingerprint(&rp).unwrap();
            assert!(
                common
                    .unconfirmed("new.rs")
                    .zip(server.as_ref())
                    .is_some_and(|(sent, server)| sent.contains(server)),
                "{path}: the upload is remembered as ulak's own send"
            );
            let remote_view = crate::baseline::Contents::from([("new.rs".into(), server)]);
            let doomed = ledger::doomed(&state, local.path(), &[]);
            assert_eq!(doomed, ["new.rs"], "{path}");
            let doomed =
                retire_moved(&state, local.path(), &mut common, &remote_view, doomed).unwrap();
            assert_eq!(
                doomed,
                ["new.rs"],
                "{path}: ulak's own upload is deleted, not brought back as the server's edit"
            );
            assert!(!common.returning("new.rs"), "{path}");
        }
    }

    fn tree_bytes(root: &std::path::Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        let mut out = std::collections::BTreeMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    let bytes = std::fs::read(&path).unwrap();
                    out.insert(path.strip_prefix(root).unwrap().to_path_buf(), bytes);
                }
            }
        }
        out
    }

    fn survey_between(
        state: &crate::config::WorkspaceStateKey,
        local: &std::path::Path,
        remote: &std::path::Path,
    ) -> Survey {
        let kept: Vec<Vec<u8>> = tree_bytes(local)
            .into_keys()
            .filter(|p| p != std::path::Path::new("compose.yaml"))
            .map(|p| p.to_str().unwrap().as_bytes().to_vec())
            .collect();
        let listing: Vec<u8> = tree_bytes(remote)
            .into_keys()
            .flat_map(|p| format!("./{}\0", p.display()).into_bytes())
            .collect();
        let common = crate::baseline::State::load(state, local).unwrap();
        let cache = crate::hashcache::Cache::open(state, local);
        let local_contents = crate::baseline::local(local, &kept).unwrap();
        let remote_contents = crate::baseline::local_remote(remote, &kept)
            .expect("install python3 to exercise the remote content protocol");
        Survey {
            plan: walk::WalkReport {
                kept,
                ..Default::default()
            },
            local: local_contents,
            remote: remote_contents,
            local_dirs: Default::default(),
            remote_dirs: Default::default(),
            listing: Some(listing),
            returning_when_listed: common.returning_names(),
            common,
            cache,
            conflicts: Default::default(),
            overwrite: Default::default(),
        }
    }

    #[test]
    fn a_dry_run_previews_pushes_pulls_deletions_and_conflicts_and_writes_nothing() {
        use crate::config::NoHistory::{Hold, Send};
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let (project, ssh) = helper_project(local.path());
        let state = project.state_key(&ssh.dest);
        let put = |root: &std::path::Path, name: &str, bytes: &str| {
            std::fs::write(root.join(name), bytes).unwrap();
        };
        let scratch = tempfile::tempdir().unwrap();
        let fingerprint = |bytes: &str| {
            put(scratch.path(), "f", bytes);
            crate::baseline::fingerprint(&scratch.path().join("f")).unwrap()
        };
        // name: (agreed, here, on the server); None is no copy.
        type Copy = Option<&'static str>;
        let files: [(&str, Copy, Copy, Copy); 9] = [
            ("same.rs", Some("a"), Some("a"), Some("a")),
            ("new.rs", None, Some("new"), None),
            ("edit.rs", Some("a"), Some("mine"), Some("a")),
            ("out.log", Some("a"), Some("a"), Some("theirs")),
            ("born.txt", None, None, Some("server-born")),
            ("both.rs", Some("a"), Some("mine"), Some("theirs")),
            ("unagreed.rs", None, Some("mine"), Some("theirs")),
            ("gone.rs", Some("a"), None, Some("a")),
            ("moved.rs", Some("a"), None, Some("theirs")),
        ];
        let mut agreed = crate::baseline::Contents::new();
        let mut claimed = Vec::new();
        for (name, common, here, there) in files {
            if let Some(bytes) = here {
                put(local.path(), name, bytes);
            }
            if let Some(bytes) = there {
                put(remote.path(), name, bytes);
            }
            if let Some(bytes) = common {
                agreed.insert(name.to_string(), fingerprint(bytes));
                claimed.push(name.as_bytes().to_vec());
            }
        }
        crate::baseline::State::load(&state, local.path())
            .unwrap()
            .record(agreed)
            .unwrap();
        ledger::store(&state, local.path(), &claimed, &[], &[]);
        let workspace_state =
            crate::intent::workspace_dir_path(state.workspace_id()).expect("a state dir");
        let before = (
            tree_bytes(local.path()),
            tree_bytes(remote.path()),
            tree_bytes(&workspace_state),
        );

        let preview = |no_history| {
            let survey = survey_between(&state, local.path(), remote.path());
            let doomed = ledger::doomed(&state, local.path(), &survey.plan.kept);
            let copies = crate::baseline::local_verdicts(remote.path(), &doomed).unwrap();
            preview_sync(
                no_history,
                &survey,
                &ledger::synced_files(&state),
                doomed,
                Vec::new(),
                Some(&copies),
                |name| !local.path().join(name).exists(),
            )
            .unwrap()
        };
        let sent = preview(Send);
        assert_eq!(sent.push, ["edit.rs", "new.rs", "unagreed.rs"]);
        assert_eq!(sent.over_history, ["unagreed.rs"]);
        assert_eq!(sent.pull, ["born.txt", "moved.rs", "out.log"]);
        assert_eq!(sent.delete, ["gone.rs"]);
        assert_eq!(sent.conflicts, ["both.rs"]);
        assert!(
            sent.kept.iter().any(|l| l.starts_with("kept: moved.rs ")),
            "{:?}",
            sent.kept
        );
        let report = sent.report();
        assert_eq!(
            (report.pushed, report.pulled, report.deleted),
            (3, 3, 1),
            "one per file, as a real sync counts its rsync events"
        );
        assert_eq!(
            report.pending_deletions, 0,
            "a preview leaves nothing pending"
        );
        assert_eq!(report.conflicts, ["both.rs"]);

        let held = preview(Hold);
        assert_eq!(held.push, ["edit.rs", "new.rs"]);
        assert!(held.over_history.is_empty(), "{:?}", held.over_history);
        assert_eq!(held.conflicts, ["both.rs", "unagreed.rs"]);
        assert_eq!(held.pull, sent.pull, "a held file is not pulled either");
        assert_eq!(held.delete, sent.delete);

        assert_eq!(
            (
                tree_bytes(local.path()),
                tree_bytes(remote.path()),
                tree_bytes(&workspace_state),
            ),
            before,
            "a dry run wrote something"
        );
    }

    #[test]
    fn a_dry_run_that_cannot_judge_its_deletions_lists_every_row() {
        let local = tempfile::tempdir().unwrap();
        let empty = tempfile::tempdir().unwrap();
        let (project, ssh) = helper_project(local.path());
        let state = project.state_key(&ssh.dest);
        std::fs::write(local.path().join("here.rs"), b"here").unwrap();
        let survey = survey_between(&state, local.path(), empty.path());
        let doomed = vec!["a.rs".to_string(), "b.rs".to_string()];
        let absent = crate::baseline::Copies {
            remote: doomed.iter().map(|p| (p.clone(), None)).collect(),
            ..Default::default()
        };
        for copies in [None, Some(&absent)] {
            let preview = preview_sync(
                crate::config::NoHistory::Send,
                &survey,
                &[],
                doomed.clone(),
                vec!["old".to_string()],
                copies,
                |name| !local.path().join(name).exists(),
            )
            .unwrap();
            assert_eq!(preview.delete, ["a.rs", "b.rs", "old/"], "{copies:?}");
            assert_eq!(preview.push, ["here.rs"]);
            assert!(preview.pull.is_empty() && preview.kept.is_empty());
            assert_eq!(preview.report().deleted, 3);
        }
    }

    #[test]
    fn a_dry_run_still_refuses_a_chosen_copy_before_it_connects() {
        let local = tempfile::tempdir().unwrap();
        let (project, ssh) = helper_project(local.path());
        let fp = inventory_footprint(local.path());
        let opts = SyncOptions {
            dry_run: true,
            max_delete_override: None,
            quiet: true,
            over_budget: OverBudget::Report,
        };
        for (keep_local, keep_remote, flag) in [
            (vec!["a.rs".to_string()], vec![], "--keep-local"),
            (vec![], vec!["a.rs".to_string()], "--keep-remote"),
        ] {
            let resolve = resolution(&keep_local, &keep_remote, false).unwrap();
            let said =
                ui::flatten(&reconcile_once(&project, &fp, &ssh, &opts, &resolve).unwrap_err());
            assert!(
                said.contains(&format!("{flag} cannot be combined with --dry-run")),
                "{said}"
            );
        }
    }

    #[test]
    fn the_dry_run_path_holds_no_writer() {
        let mine = include_str!("sync.rs");
        let code = &mine[..mine.find("\n#[cfg(test)]").expect("the tests")];
        let preview = include_str!("preview.rs");
        let preview = &preview[..preview.find("\n#[cfg(test)]").expect("the tests")];
        let body_in = |code: &'static str, head: &str| -> &'static str {
            let at = code.find(head).expect(head);
            &code[at..][..code[at..].find("\n}\n").expect("it ends")]
        };
        let body_of = |head: &str| body_in(code, head);
        let method_of = |head: &str| {
            let at = code.find(head).expect(head);
            &code[at..][..code[at..].find("\n    }\n").expect("it ends")]
        };
        for (name, body) in [
            ("dry_run", body_of("\nfn dry_run(")),
            (
                "preview_sync",
                body_in(preview, "\npub(crate) fn preview_sync("),
            ),
            ("Survey::read", method_of("\n    fn read(")),
        ] {
            for writer in [
                "ensure_workspace(",
                "prepare(",
                ".record(",
                "record_unconfirmed(",
                "mark_returning(",
                "end_return(",
                "ledger::store(",
                "ledger::forget(",
                ".save(",
                ".finish(",
                ".confirm(",
                "channel_send(",
                "rsync_pass",
                "delete_remote(",
                "record_pending_deletions(",
                "retire_",
                "claim_returned(",
            ] {
                assert!(!body.contains(writer), "{name} calls {writer}");
            }
        }
        let take = method_of("\n    fn take_in(");
        assert!(
            take.find("if persist {").expect("a guarded save")
                < take.find("cache.save()").expect("the save"),
        );
        assert!(
            take.contains("!persist,"),
            "the server's cache is read only"
        );
        assert!(
            body_of("\nfn dry_run(").contains("Survey::read("),
            "the dry run surveys read-only"
        );
    }

    #[test]
    fn a_dry_run_lists_the_rows_a_sync_would_keep_apart_from_its_deletions() {
        let local = tempfile::tempdir().unwrap();
        let (project, ssh) = helper_project(local.path());
        let state = project.state_key(&ssh.dest);
        let mut common = crate::baseline::State::load(&state, local.path()).unwrap();
        let [a, b, c, d] = ["a", "b", "c", "d"].map(|x| format!("f:420:{x}"));
        common
            .record(crate::baseline::Contents::from([
                ("edited.rs".into(), Some(a.clone())),
                ("gone.rs".into(), Some(a.clone())),
            ]))
            .unwrap();
        common
            .record_unconfirmed(std::collections::BTreeMap::from([(
                "theirs.rs".to_string(),
                c.clone(),
            )]))
            .unwrap();
        let remote = crate::baseline::Contents::from([
            ("edited.rs".into(), Some(b.clone())),
            ("gone.rs".into(), Some(a.clone())),
            ("theirs.rs".into(), Some(d.clone())),
            ("unagreed.rs".into(), Some(b.clone())),
        ]);
        let doomed = ["edited.rs", "gone.rs", "theirs.rs", "unagreed.rs"]
            .map(String::from)
            .to_vec();
        let copies = crate::baseline::Copies {
            remote,
            ..Default::default()
        };
        let DeletionPreview {
            delete: deleted,
            home,
            kept,
        } = preview_deletions(doomed, &common, &copies);
        assert_eq!(deleted, ["gone.rs", "unagreed.rs"]);
        assert_eq!(home, ["edited.rs", "theirs.rs"], "both come home instead");
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert!(
            kept.iter()
                .any(|l| l.starts_with("kept: edited.rs ") && l.contains("changed on the server")),
            "{kept:?}"
        );
        assert!(
            kept.iter()
                .any(|l| l.starts_with("kept: theirs.rs ") && l.contains("never landed")),
            "{kept:?}"
        );
        let reloaded = crate::baseline::State::load(&state, local.path()).unwrap();
        assert!(
            reloaded.unconfirmed("theirs.rs").is_some(),
            "nothing was settled"
        );

        let mine = include_str!("sync.rs");
        let body_in = |mine: &'static str, head: &str| -> &'static str {
            let at = mine.find(head).expect(head);
            &mine[at..][..mine[at..].find("\n}\n").expect("it ends")]
        };
        let body_of = |head: &str| body_in(mine, head);
        let decided = body_in(include_str!("preview.rs"), "\npub(crate) fn preview_sync(");
        assert!(
            decided
                .find("preview_deletions(")
                .expect("the dry run judges")
                < decided.find("delete: doomed").expect("or lists every row"),
        );
        for body in [decided, body_of("\nfn dry_run(")] {
            assert!(!body.contains("retire_"), "a dry run retires nothing");
        }
    }

    #[test]
    fn no_history_send_names_each_file_it_sends_over_on_every_path() {
        let (a, b) = ("f:420:a".to_string(), "f:420:b".to_string());
        let names = ["agreed.rs", "gone.rs", "new.rs", "over.rs", "same.rs"]
            .map(String::from)
            .to_vec();
        let base = crate::baseline::Contents::from([("agreed.rs".into(), Some(b.clone()))]);
        let local = crate::baseline::Contents::from([
            ("agreed.rs".into(), Some(a.clone())),
            ("gone.rs".into(), None),
            ("new.rs".into(), Some(a.clone())),
            ("over.rs".into(), Some(a.clone())),
            ("same.rs".into(), Some(a.clone())),
        ]);
        let remote = crate::baseline::Contents::from([
            ("agreed.rs".into(), Some(b.clone())),
            ("gone.rs".into(), Some(b.clone())),
            ("new.rs".into(), None),
            ("over.rs".into(), Some(b.clone())),
            ("same.rs".into(), Some(a.clone())),
        ]);
        assert_eq!(
            sent_without_history(&names, &base, &local, &remote),
            [&"over.rs".to_string()]
        );

        let mut checked = 0;
        for mine in [include_str!("sync.rs"), include_str!("preview.rs")] {
            let code = &mine[..mine.find("\n#[cfg(test)]").expect("the tests")];
            for needle in [format!("{}(", "may_push"), format!("{}(", "push_selection")] {
                for (at, _) in code.match_indices(&needle) {
                    if in_a_comment(code, at) || code[..at].trim_end().ends_with("fn") {
                        continue;
                    }
                    let head = enclosing_fn(code, at);
                    let body = &code[head..][..code[head..].find("\n}\n").expect("it ends")];
                    let decl = body.trim_start().trim_start_matches("pub(crate) ");
                    if decl.starts_with("fn push_selection(") {
                        continue;
                    }
                    if decl.starts_with("fn preview_sync(") {
                        assert!(body.contains("sent_without_history("), "{body}");
                        continue;
                    }
                    assert!(
                        body.contains("say_what_no_history_sends("),
                        "a push decided by may_push sends without naming the no-history files:\n{}",
                        body.lines().nth(1).unwrap_or_default()
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked >= 3, "expected three pushes, found {checked}");
    }

    #[test]
    fn a_re_laid_out_workspace_starts_the_ledger_over() {
        let id = format!("sync-relaid-{}", std::process::id());
        let state =
            crate::config::WorkspaceKey::from_namespace("sync-relaid", std::path::Path::new(&id))
                .unwrap()
                .state_key("test-server");
        let anchor = std::path::Path::new("/repo");
        ledger::store(&state, anchor, &[b"site/index.html".to_vec()], &[], &[]);
        let mut doomed = vec!["site/old.txt".to_string()];
        let mut doomed_dirs = vec!["site/old".to_string()];

        on_layout(Layout::Kept, &state, &mut doomed, &mut doomed_dirs);
        assert_eq!(
            ledger::synced_files(&state),
            vec![b"site/index.html".to_vec()]
        );
        assert_eq!(doomed.len(), 1);
        assert_eq!(doomed_dirs.len(), 1);

        on_layout(Layout::Relaid, &state, &mut doomed, &mut doomed_dirs);
        assert!(
            ledger::synced_files(&state).is_empty(),
            "a row that survives a re-layout hides the server's own work from the pull"
        );
        assert!(
            doomed.is_empty() && doomed_dirs.is_empty(),
            "the paths this sync was about to delete went with the directory"
        );
        ledger::forget(&state);
    }

    #[test]
    fn only_a_lifted_deletion_budget_is_announced() {
        use crate::config::DeleteBudget;
        assert_eq!(
            budget_note(DeleteBudget::Unlimited).as_deref(),
            Some("deletion budget: unlimited")
        );
        assert_eq!(budget_note(DeleteBudget::Limit(25)), None);
        assert_eq!(budget_note(DeleteBudget::Limit(0)), None);
    }
}
