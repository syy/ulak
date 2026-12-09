//! The server-side workspace directory: whose it is and where it lives.

use anyhow::{Context, Result};

use crate::config::Project;
use crate::ssh::{Ssh, sh_quote};
use crate::ui::{self, fail};
use crate::walk;

/// A re-layout empties the workspace, so the ledger must start over: a claim about
/// a file that is no longer there is worse than none.
#[derive(Debug, PartialEq, Clone, Copy)]
pub(crate) enum Layout {
    Kept,
    Relaid,
}

pub fn claim_workspace(ssh: &Ssh, project: &Project) -> Result<()> {
    ensure_workspace(ssh, project)?;
    Ok(())
}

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

pub(crate) fn ensure_workspace(ssh: &Ssh, project: &Project) -> Result<Layout> {
    let remote_dir = project.remote_dir();
    let base = ".ulak/workspaces";
    let namespace_dir = project.remote_namespace_root();
    let workspace_dir = project.remote_workspace_root();
    let manifest_path = project.remote_manifest_path();
    let id = project.workspace_id();
    let state = project.state_key(&ssh.dest);
    // Not persisted yet: which uuid is ours depends on what the server holds. A declared
    // identity is no bypass: `verify_owner` still refuses another project's workspace.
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

    // No `--` separator: busybox tools lack it, and these paths are never dash-led.
    // Leases are fenced in this round so rsync never writes behind a live helper batch.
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
        // Read before `mark_synced`, or every first sync would look like an upgrade.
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
        // Anchors only widen: a server anchor containing ours means our record was stale.
        // Record it and stop; relaying out would `rm -rf` the wider layout just pushed.
        if server_holds_the_wider_anchor(&existing.anchor, &candidate.anchor) {
            crate::invocation::record_anchor(id, std::path::Path::new(&existing.anchor));
            return Err(anchor_moved_under_us(&existing.anchor));
        }
        relayout(ssh, project, &existing.anchor, &candidate, &candidate_json)?;
        layout = Layout::Relaid;
    }
    crate::invocation::record_anchor(id, &project.anchor);
    crate::invocation::mark_synced(&state);
    Ok(layout)
}

#[derive(Debug, PartialEq, Eq)]
struct Identity<'a> {
    known: Option<&'a str>,
    record: Option<&'a str>,
}

// An unchanged declaration is not rewritten: `record_uuid` truncates first, and a
// concurrent ulak that reads no claim is sent to the ownership question.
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

#[derive(Debug, PartialEq)]
enum Owner {
    Ours,
    Adopt,
    Ambiguous,
}

fn settle_uuid(mine: &str, on_server: &str, synced_before: bool) -> Owner {
    if on_server == mine {
        Owner::Ours
    } else if synced_before {
        Owner::Adopt
    } else {
        Owner::Ambiguous
    }
}

// The answer is recorded for good, so it is never guessed without a terminal.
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

// Never prints the uuid: copying it from a refusal would be adopting without deciding.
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
    // `protect` paths live only on the server, and the `rm -rf` below removes them.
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

fn server_holds_the_wider_anchor(server: &str, ours: &str) -> bool {
    !server.is_empty() && std::path::Path::new(ours).starts_with(std::path::Path::new(server))
}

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

// Writes the manifest back in the same round, so a dropped link never leaves an
// anchor-less workspace.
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
        assert!(server_holds_the_wider_anchor("/w", "/w/repo"));
        assert!(server_holds_the_wider_anchor("/w", "/w/repo/deep"));
        assert!(!server_holds_the_wider_anchor("/w/repo", "/w"));
        assert!(!server_holds_the_wider_anchor("/w/rep", "/w/repo"));
        assert!(!server_holds_the_wider_anchor("", "/w/repo"));
    }

    #[test]
    fn clients_sharing_a_namespace_keep_their_own_uuid_and_an_upgrade_adopts() {
        assert_eq!(settle_uuid("mine", "theirs", false), Owner::Ambiguous);

        assert_eq!(settle_uuid("mine", "mine", false), Owner::Ours);

        assert_eq!(settle_uuid("mine", "theirs", true), Owner::Adopt);
    }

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
        assert!(
            script.contains("rm -rf '.ulak/workspaces/alice/abc/my app'"),
            "{script}"
        );
        assert!(script.contains("umask 077") && script.contains("chmod 700"));
        assert!(
            script.contains(
                "printf '%s' '{\"uuid\":\"u\"}' > .ulak/workspaces/alice/abc/manifest.json"
            ),
            "{script}"
        );

        let refused = crate::ui::flatten(&relayout_refused("ulak sync"));
        assert!(
            refused.contains("rerun and confirm: ulak sync")
                && refused.contains("relative to the project again"),
            "{refused}"
        );
    }
}
