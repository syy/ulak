//! The server-side workspace directory: whose it is and where it lives.
//!
//! Before anything touches the tree on the server, the workspace's
//! manifest says whether the directory is ours (`ensure_workspace`,
//! `claim_workspace`). The identity a project declares is read before this
//! machine's own record, and a uuid is minted only when neither exists
//! (`declared_identity`). A workspace another client created is adopted
//! or refused (`settle_uuid`, `adopt_or_refuse`). An anchor that moved
//! re-lays the workspace out: the directory is emptied and the manifest
//! written back (`relayout`), and the caller learns it through `Layout`,
//! because a ledger claim about a file that is no longer there is worse
//! than no claim (`sync::on_layout` starts the ledger over).

use anyhow::{Context, Result};

use crate::config::Project;
use crate::ssh::{Ssh, sh_quote};
use crate::ui::{self, fail};
use crate::walk;

/// What `ensure_workspace` found on the server, as far as the ledger is
/// concerned. A re-layout empties the workspace directory, and a claim
/// about a file that is no longer there is worse than no claim at all —
/// it is what the pull would refuse to bring home.
#[derive(Debug, PartialEq, Clone, Copy)]
pub(crate) enum Layout {
    /// The workspace on the server is the one we left there.
    Kept,
    /// The anchor moved, so the directory was removed and remade empty.
    Relaid,
}

/// The same preparation `run_sync` does first, for a command that has
/// nothing to push but is still going to touch the tree on the server.
///
/// `run_sync` was the only way in, so a run that named no local path
/// skipped it — and with it the one check that says the workspace
/// directory is ours. `docker run --cidfile x.cid` then went straight
/// to `mkdir -p` and `rm -f` inside a directory no manifest had been
/// read from.
pub fn claim_workspace(ssh: &Ssh, project: &Project) -> Result<()> {
    ensure_workspace(ssh, project)?;
    Ok(())
}

/// Whether the server holds this workspace's project directory, asked
/// without creating it: a dry run must not do what `ensure_workspace`
/// does, and baseline.py cannot open a directory that is not there.
pub(crate) fn workspace_exists(ssh: &Ssh, project: &Project) -> Result<bool> {
    let out = ssh.run_checked(
        &format!(
            "if [ -d {} ]; then echo present; fi",
            sh_quote(&project.remote_dir())
        ),
        "checking the workspace",
    )?;
    Ok(out.stdout.trim_ascii() == b"present")
}

/// Create the 0700 workspace tree AND settle the identity contract in one
/// round: write our manifest if none exists, then read whichever one is
/// there and verify it belongs to us before anything mutates.
pub(crate) fn ensure_workspace(ssh: &Ssh, project: &Project) -> Result<Layout> {
    let remote_dir = project.remote_dir();
    let base = ".ulak/workspaces";
    let namespace_dir = project.remote_namespace_root();
    let workspace_dir = project.remote_workspace_root();
    let manifest_path = project.remote_manifest_path();
    let id = project.workspace_id();
    let state = project.state_key(&ssh.dest);
    // The UUID this machine already minted, or one it would mint. It is
    // NOT persisted yet: which of the two is ours depends on what the
    // server turns out to be holding, and that is only known below.
    // A declared identity stands in for this machine's memory. It is not
    // a bypass: `verify_owner` below still refuses a workspace belonging
    // to another project. It only answers the one question the server
    // cannot — "is that one mine?" — which otherwise stops a second CI
    // run dead, since the fresh state directory has no claim to compare.
    let declared = crate::config::declared_workspace_uuid()?;
    let remembered = crate::invocation::recorded_uuid(id);
    let identity = declared_identity(declared.as_deref(), remembered.as_deref());
    if let Some(fresh) = identity.record {
        crate::invocation::record_uuid(id, fresh);
    }
    let recorded = identity.known;
    let mine = match recorded {
        Some(u) => u.to_string(),
        None => crate::hashid::uuid_v4()?,
    };
    let candidate = crate::manifest::Manifest::candidate(project, &ssh.dest, mine.clone())?;
    let candidate_json = serde_json::to_string(&candidate).context("cannot serialize manifest")?;

    // No `--` separator: busybox tools lack it, and these paths are ours
    // (always ".ulak/workspaces/..." — never dash-led).
    // The previous transfer leases are retired in this same round trip:
    // every full push passes through here, and rsync must never write
    // behind a helper that is still applying an earlier batch (stream.rs).
    let script = format!(
        "umask 077 && mkdir -p {dir} && chmod 700 {b} {ns} {ws} {dir} && \
         if [ -f {m} ]; then cat {m}; else printf '%s' {json} > {m} && cat {m}; fi && {fence}",
        dir = sh_quote(&remote_dir),
        b = sh_quote(base),
        ns = sh_quote(&namespace_dir),
        ws = sh_quote(&workspace_dir),
        m = sh_quote(&manifest_path),
        json = sh_quote(&candidate_json),
        fence = crate::stream::fence_script(&workspace_dir),
    );
    let out = ssh.run_checked(&script, "preparing the workspace")?;
    let clean = crate::management::root_command(project, &["clean"]);
    let sync = crate::management::root_command(project, &["sync"]);
    let existing = crate::manifest::parse(&out.stdout, &clean, &sync)?;
    existing.verify_owner(&candidate, &clean, &sync)?;
    if recorded.is_none() {
        // Read BEFORE mark_synced below, or every first sync would look
        // like an upgrade of a workspace this machine already owned.
        let ours_before = crate::invocation::ever_synced(&state);
        let settled = match settle_uuid(&mine, &existing.uuid, ours_before) {
            Owner::Ours => mine.clone(),
            Owner::Adopt => existing.uuid.clone(),
            Owner::Ambiguous => adopt_or_refuse(&existing, &ssh.dest, &mine, id, project)?,
        };
        crate::invocation::record_uuid(id, &settled);
    }
    let mut layout = Layout::Kept;
    if !existing.anchor.is_empty() && existing.anchor != candidate.anchor {
        // Anchors only ever widen — `invocation::workspace_anchor` is
        // monotone — so a server anchor that CONTAINS this one is never
        // a layout this invocation should be making. It means the record
        // it widened against was not current, and there are two ways to
        // get there: the local state directory is gone (so there was
        // nothing to widen against), or another ulak settled a wider
        // anchor in between — the record is read before the workspace
        // lock is taken and written under it, so two commands started
        // together both read the old one.
        //
        // Relaying out here would `rm -rf` the wider layout the other
        // side had just pushed, `protect` and all, or — with no terminal
        // to ask in — refuse in a way that reads like the workspace is
        // broken. Neither is true: the server is right and this
        // invocation's paths are simply computed against the wrong base.
        // Writing the server's anchor down is the whole repair; the same
        // command run again widens to it and agrees.
        if server_holds_the_wider_anchor(&existing.anchor, &candidate.anchor) {
            crate::invocation::record_anchor(id, std::path::Path::new(&existing.anchor));
            return Err(anchor_moved_under_us(&existing.anchor));
        }
        relayout(ssh, project, &existing.anchor, &candidate, &candidate_json)?;
        layout = Layout::Relaid;
    }
    // What the server is laid out under, now that this round has settled
    // it. Read back by `invocation::workspace_anchor`, so the next
    // command — which may compute a NARROWER anchor for the same
    // workspace — widens to this one instead of asking for a relayout
    // that would undo this one's.
    crate::invocation::record_anchor(id, &project.anchor);
    crate::invocation::mark_synced(&state);
    Ok(layout)
}

/// What a declaration means for this run: the uuid to proceed under, and
/// the claim this machine still has to write down.
#[derive(Debug, PartialEq, Eq)]
struct Identity<'a> {
    /// `None` is a workspace this machine can name no uuid for — one has
    /// to be minted and then settled against the server.
    known: Option<&'a str>,
    /// `None` is nothing to write: the state directory already says this.
    record: Option<&'a str>,
}

/// The declaration is this machine's memory when it has none, and it is
/// written down as well as used — a runner whose state DOES survive then
/// keeps reaching the same workspace once the variable is taken back out
/// of the pipeline.
///
/// Writing it down again unchanged is not free: `record_uuid` truncates
/// before it writes, so every needless rewrite is a window in which
/// another ulak reads no claim at all — and a claim read as absent is
/// what sends a machine to the ownership question below.
fn declared_identity<'a>(declared: Option<&'a str>, recorded: Option<&'a str>) -> Identity<'a> {
    let Some(declared) = declared else {
        return Identity {
            known: recorded,
            record: None,
        };
    };
    Identity {
        known: Some(declared),
        record: (recorded != Some(declared)).then_some(declared),
    }
}

/// Who the workspace on the server belongs to, for a machine that has no
/// record of it.
#[derive(Debug, PartialEq)]
enum Owner {
    /// The server carries the uuid we just proposed: we created this
    /// workspace moments ago.
    Ours,
    /// The server's manifest predates the local record and this machine
    /// HAS synced this workspace before — a v0.3 workspace of our own. Adopt
    /// it rather than declaring our own project foreign to itself.
    Adopt,
    /// The server carries a stranger's uuid and this machine has never
    /// synced the workspace. Nothing on the server can settle this: two
    /// machines sharing a username and a checkout path produce an
    /// identical identity AND an identical local_root, which is exactly
    /// why `verify_owner` waves them both through. Only a human knows.
    Ambiguous,
}

/// `synced_before` is the only discriminator that exists here, and it is
/// not always present — a machine whose state directory was reset has
/// lost it while its workspace on the server lives on. That case used to
/// resolve silently to "not mine", which locked the workspace away behind a
/// message whose only way out was `ulak clean`, i.e. destroying it.
/// Measured on a real project: a v0.3 workspace this very machine had
/// created was declared foreign, and the honest answer — "that is mine,
/// take it back" — did not exist anywhere in the product.
fn settle_uuid(mine: &str, on_server: &str, synced_before: bool) -> Owner {
    if on_server == mine {
        Owner::Ours
    } else if synced_before {
        Owner::Adopt
    } else {
        Owner::Ambiguous
    }
}

/// Ask the human standing here, or stop and say why.
///
/// The decision is recorded once and forever after, so it must never be
/// made by a process nobody is watching: a service with no terminal that
/// guessed "not mine" would settle the question before its owner ever
/// saw it — which is precisely how a workspace ends up unreachable except
/// by deleting it.
fn adopt_or_refuse(
    existing: &crate::manifest::Manifest,
    dest: &str,
    mine: &str,
    id: &str,
    project: &Project,
) -> Result<String> {
    use std::io::IsTerminal;
    let sync = crate::management::root_command(project, &["sync"]);
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Err(unowned_without_a_terminal(
            dest,
            &sync,
            &project.remote_manifest_path(),
        ));
    }
    ui::warn(&format!(
        "this project already has a workspace on {dest}, and this machine has no record of creating it"
    ));
    ui::dim(&format!(
        "it says it was made for {} — that is either THIS machine before its state was reset, or a second machine using the same checkout path",
        existing.local_root
    ));
    ui::dim("adopting means this machine maintains it; refusing means Ulak leaves it alone");
    if ui::confirm("Is that workspace yours? Adopt it")? {
        Ok(existing.uuid.clone())
    } else {
        ui::warn("left alone — Ulak will not sync or tunnel that workspace from here");
        if let Some(claim) = crate::intent::workspace_dir_path(id).map(|d| d.join("uuid")) {
            ui::dim(&format!(
                "to change your mind: rm {}   then: {sync}",
                claim.display(),
            ));
        }
        Ok(mine.to_string())
    }
}

/// `adopt_or_refuse` with nobody to ask. A CI job or an agent has no
/// terminal to rerun in, so the refusal also names the answer it can give
/// in advance: the identity the workspace was declared with, which a
/// person reads off the server and decides to claim. It is never printed
/// here — copying it from a refusal would be adopting without deciding.
fn unowned_without_a_terminal(dest: &str, sync: &str, manifest: &str) -> anyhow::Error {
    let var = "ULAK_WORKSPACE_UUID";
    fail!(
        "the workspace for this project already exists on {dest}, created by an Ulak installation that left no record on this machine"
    )
    .now(format!(
        "run this in a terminal, where it can ask you once: {sync}"
    ))
    .now(format!(
        "or, without a terminal, if that workspace is yours: read its uuid with ssh {} {} and run with {var}=<that uuid>",
        sh_quote(dest),
        sh_quote(&format!("cat ~/{manifest}"))
    ))
    .into_err()
}

/// The footprint reached outside its old base, so the anchor moved and
/// every synced path now sits at a different depth. No silent move.
/// Doing it quietly would leave a full shadow copy of the old layout
/// behind — the workspace would double in size and `compose` would keep
/// reading the stale half.
fn relayout(
    ssh: &Ssh,
    project: &Project,
    old_anchor: &str,
    candidate: &crate::manifest::Manifest,
    candidate_json: &str,
) -> Result<()> {
    ui::warn(&format!(
        "this project now reaches outside its old workspace base:\n  was: {old_anchor}\n  now: {}",
        candidate.anchor
    ));
    ui::dim("the server copy has to be laid out again — local files are not touched");
    // Which was the whole of what this prompt used to say, and alone it
    // is misleading in the one direction that costs something. The
    // `rm -rf` below empties the entire remote workspace, and `protect`
    // names precisely the paths that live there and NOWHERE else: a
    // database directory the container writes and ulak deliberately
    // never pushes, never deletes and never pulls home. "Local files are
    // not touched" is true of those too, and useless — there is no local
    // copy to be touched. Naming them is the difference between a
    // question somebody can answer and one they can only agree to.
    // Where the server holds them now: under the layout being replaced.
    let protect = walk::rebase(
        &project.config.sync,
        &project.inv.project_dir,
        std::path::Path::new(old_anchor),
    )
    .protect;
    if !protect.is_empty() {
        ui::warn(&format!(
            "server-owned data is emptied with it, and nothing here holds a copy: {}",
            protect.join(", ")
        ));
        ui::dim(&format!(
            "copy it off first if you need it, e.g.: scp -r {}:{}/{} .",
            ssh.dest,
            project.remote_dir_shown(),
            protect[0]
        ));
    }
    if !ui::confirm("re-lay out the workspace on the server?")? {
        let sync = crate::management::root_command(project, &["sync"]);
        return Err(relayout_refused(&sync));
    }
    let script = relayout_script(
        &project.remote_dir(),
        &project.remote_manifest_path(),
        candidate_json,
    );
    ssh.run_checked(&script, "re-laying out the workspace")?;
    ui::ok("workspace re-laid out — the next sync fills it");
    Ok(())
}

/// Saying no to the re-layout stops the sync, and stopping is only half
/// an answer.
///
/// Whoever refuses is standing at a terminal with a question they did
/// not expect, and both ways out are real: run it again and say yes, or
/// keep the old layout by making the reference relative to the project
/// again. Without the second one, "no" reads as a dead end and the only
/// way anybody finds out otherwise is by reading this file.
/// Does the server's anchor CONTAIN the one this invocation computed?
///
/// Split out so the decision can be tested without a server, the same
/// reason `invocation::widen` is split from the read around it. Both are
/// ancestors of the same project root — the workspace id hashes that
/// root, so one anchor cannot be a stranger to the other — which is what
/// makes "contains" the only question worth asking.
fn server_holds_the_wider_anchor(server: &str, ours: &str) -> bool {
    !server.is_empty() && std::path::Path::new(ours).starts_with(std::path::Path::new(server))
}

/// The server is laid out under a wider base than this command worked
/// out for itself, so its paths would land beside the tree instead of
/// in it. Nothing is broken and nothing needs re-laying out.
fn anchor_moved_under_us(server_anchor: &str) -> anyhow::Error {
    fail!(
        "this workspace is laid out under {server_anchor} on the server, which is wider than this command worked out on its own"
    )
    .now("run the same command again — that base is written down now, and the next run uses it")
    .into_err()
}

fn relayout_refused(sync: &str) -> anyhow::Error {
    fail!(
        "sync stopped: the workspace still uses the old layout, so the new reference would be missing on the server"
    )
    .now(format!("rerun and confirm: {sync}"))
    .now("or keep the old layout by making the reference relative to the project again")
    .into_err()
}

/// The one `rm -rf` ulak ever aims at a workspace, built where it can be
/// read as a whole and asserted on. It empties the workspace DIRECTORY
/// and immediately writes the new manifest back, so a link that dies
/// mid-round leaves a workspace whose manifest still describes it —
/// never an anchor-less directory the next run would have to guess at.
fn relayout_script(remote_dir: &str, manifest_path: &str, candidate_json: &str) -> String {
    format!(
        "umask 077 && rm -rf {dir} && mkdir -p {dir} && chmod 700 {dir} && printf '%s' {json} > {m}",
        dir = sh_quote(remote_dir),
        m = sh_quote(manifest_path),
        json = sh_quote(candidate_json),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With no terminal the refusal still has a way forward that needs
    /// none — declaring the workspace's identity — and never prints the
    /// identity itself.
    #[test]
    fn an_unowned_workspace_without_a_terminal_names_the_declared_identity_way_out() {
        let said = ui::flatten(&unowned_without_a_terminal(
            "me@box",
            "ulak sync",
            ".ulak/workspaces/ns/abc/manifest.json",
        ));
        assert!(said.contains("run this in a terminal, where it can ask you once: ulak sync"));
        assert!(
            said.contains(
                "read its uuid with ssh me@box 'cat ~/.ulak/workspaces/ns/abc/manifest.json' and run with ULAK_WORKSPACE_UUID=<that uuid>"
            ),
            "{said}"
        );
    }

    #[test]
    fn a_server_anchor_that_contains_ours_is_a_stale_read_not_a_relayout() {
        // Anchors only widen and both are ancestors of the same root, so
        // "does the server's contain ours?" is the whole question. Yes
        // means this invocation widened against a record that was not
        // current — the state directory is gone, or another ulak settled
        // a wider anchor between this one's read and its lock — and
        // `rm -rf`-ing the server for that would destroy the wider
        // layout the other side had just pushed.
        assert!(server_holds_the_wider_anchor("/w", "/w/repo"));
        assert!(server_holds_the_wider_anchor("/w", "/w/repo/deep"));
        // A genuine widening, which is what relayout is actually for.
        assert!(!server_holds_the_wider_anchor("/w/repo", "/w"));
        // Component-wise: a shared prefix of NAME is not containment.
        assert!(!server_holds_the_wider_anchor("/w/rep", "/w/repo"));
        // A server holding no anchor makes no claim about anything.
        assert!(!server_holds_the_wider_anchor("", "/w/repo"));
    }

    #[test]
    fn clients_sharing_a_namespace_keep_their_own_uuid_and_an_upgrade_adopts() {
        // Automatic namespaces keep ordinary clients apart. Two clients
        // can deliberately configure the same namespace, though, and if
        // their checkout paths also match the manifest identity and
        // local_root are IDENTICAL — so only the UUID can tell the claims
        // apart. With two services running around the clock, the cost of
        // getting this wrong is a permanent delete/push ping-pong.
        // Nothing on the server can settle this one, so it is NOT
        // decided here: it goes to whoever is standing at the terminal,
        // and to nobody at all when there is no terminal. Measured on a
        // real project: deciding it silently locked a workspace this very
        // machine had created behind a message whose only way out was to
        // destroy it.
        assert_eq!(settle_uuid("mine", "theirs", false), Owner::Ambiguous);

        // The workspace we just created carries the uuid we proposed.
        assert_eq!(settle_uuid("mine", "mine", false), Owner::Ours);

        // A v0.3 workspace of OUR OWN: the server's manifest predates the
        // local record, and refusing it would declare our own project
        // foreign to itself on the first upgrade.
        assert_eq!(settle_uuid("mine", "theirs", true), Owner::Adopt);
    }

    /// The run a declaration exists for is the one with no memory of its
    /// own: the SECOND job on a wiped runner, whose fresh state directory
    /// would otherwise mint a uuid, fail to match the one the server kept
    /// from the first job, and be refused — on a machine with no terminal
    /// to answer the ownership question in.
    ///
    /// Repeating a claim that is already written down is not a write:
    /// `record_uuid` truncates before it writes, so a rewrite on every
    /// command is a window in which a concurrent ulak reads no claim at
    /// all, which is exactly the state that asks the ownership question.
    #[test]
    fn a_declared_identity_is_recorded_once_and_not_rewritten_while_it_holds() {
        assert_eq!(
            declared_identity(Some("D-1"), None),
            Identity {
                known: Some("D-1"),
                record: Some("D-1"),
            },
            "the wiped runner: the declaration is the only memory there is"
        );
        assert_eq!(
            declared_identity(Some("D-1"), Some("D-1")),
            Identity {
                known: Some("D-1"),
                record: None,
            },
            "already written down — saying it again only truncates the claim"
        );
        assert_eq!(
            declared_identity(Some("D-2"), Some("D-1")),
            Identity {
                known: Some("D-2"),
                record: Some("D-2"),
            },
            "the pipeline names the workspace, not a record left by an older one"
        );
        assert_eq!(
            declared_identity(None, Some("U-1")),
            Identity {
                known: Some("U-1"),
                record: None,
            },
            "nothing declared: this machine's own claim stands, untouched"
        );
        assert_eq!(
            declared_identity(None, None),
            Identity {
                known: None,
                record: None,
            },
            "a first sync mints its own uuid, and claims nothing before the server answers"
        );
    }

    #[test]
    fn a_declared_identity_is_read_before_this_machines_own_record() {
        let mine = include_str!("workspace.rs");
        let at = mine
            .find("fn ensure_workspace(")
            .expect("ensure_workspace to still be here");
        let body = &mine[at..at + mine[at..].find("\n}\n").unwrap_or(0)];
        let declared = body
            .find("declared_workspace_uuid")
            .expect("ensure_workspace to consult the declared identity");
        let recorded = body
            .find("recorded_uuid")
            .expect("ensure_workspace to still read this machine's record");
        assert!(
            declared < recorded,
            "the declared identity must be read before the local record"
        );
        // And it must not reach for a fresh uuid when one was declared.
        let minted = body.find("uuid_v4").expect("the mint to still be here");
        assert!(
            declared < minted,
            "a declared identity must pre-empt minting"
        );
    }

    #[test]
    fn a_re_layout_empties_the_workspace_and_writes_the_manifest_back() {
        let script = relayout_script(
            ".ulak/workspaces/alice/abc/my app",
            ".ulak/workspaces/alice/abc/manifest.json",
            "{\"uuid\":\"u\"}",
        );
        // A name with a space in it must not become two arguments —
        // `rm -rf .ulak/workspaces/alice/abc/my app` would take the whole
        // hash directory and then some.
        assert!(
            script.contains("rm -rf '.ulak/workspaces/alice/abc/my app'"),
            "{script}"
        );
        assert!(script.contains("umask 077") && script.contains("chmod 700"));
        // The manifest is written back in the SAME round: a link that
        // dies here must not leave a workspace whose manifest describes
        // the layout that was just removed.
        assert!(
            script.contains(
                "printf '%s' '{\"uuid\":\"u\"}' > .ulak/workspaces/alice/abc/manifest.json"
            ),
            "{script}"
        );

        // And saying no stops the sync with both ways out, not just the
        // obvious one — the user who refuses is the one least likely to
        // know that keeping the old layout is a choice they still have.
        let refused = crate::ui::flatten(&relayout_refused("ulak sync"));
        assert!(
            refused.contains("rerun and confirm: ulak sync")
                && refused.contains("relative to the project again"),
            "{refused}"
        );
    }
}
