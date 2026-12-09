//! The dry run's decisions and report: what a real sync would do.
//!
//! A dry run is the same survey with nothing written (`Survey::read`):
//! neither digest cache is saved, the workspace is not created (a missing
//! one reads as a server holding nothing), and no selection is recorded,
//! claimed or sent. `preview_sync` makes every decision with the
//! functions the real sync decides with, so the preview names the pushes,
//! the pulls (with the deleted rows whose server copy comes home), the
//! deletions and the held conflicts the real sync would reach over the
//! same survey. The doomed rows are split by the same judgements as
//! `sync::judge_doomed` without retiring anything (`preview_deletions`).
//! sync.rs owns the dry run's reads (`sync::dry_run`) and its printing;
//! this module owns the decisions and the lines, kept pure so they are
//! tested without a server or a terminal.

use anyhow::Result;

use crate::sync::{
    Survey, SyncReport, conflicts_among, dir_selection, pull_selection, push_selection,
    sent_without_history, spare_dirs_above, split_moved, split_never_landed, split_verdicts,
};

/// What a dry run found a real sync would do, in the order it would.
/// Every list is sorted; a directory ends in `/`.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Preview {
    /// Files and directories the push would send (`push_selection`,
    /// `dir_selection`).
    pub(crate) push: Vec<String>,
    /// The pushes that replace a differing server copy with no agreed
    /// content on record, under `[sync] no_history = "send"`.
    pub(crate) over_history: Vec<String>,
    /// Files the pull would bring home: server output over an unchanged
    /// local copy (`pull_selection`), server-born files absent here, and
    /// deleted files whose server copy comes home instead.
    pub(crate) pull: Vec<String>,
    /// Files and directories the removal would take off the server.
    pub(crate) delete: Vec<String>,
    /// A line for each claimed deletion a real sync keeps, saying why.
    pub(crate) kept: Vec<String>,
    /// Files held with both copies kept and neither chosen
    /// (`conflicts_among`), including no-history divergence under
    /// `[sync] no_history = "hold"`.
    pub(crate) conflicts: Vec<String>,
}

impl Preview {
    /// The report a dry run returns: what a real sync would count, with
    /// no deletion pending, since none was listed and left.
    pub(crate) fn report(&self) -> SyncReport {
        SyncReport {
            pushed: self.push.len(),
            deleted: self.delete.len(),
            pulled: self.pull.len(),
            pending_deletions: 0,
            pending_why: crate::sync::Unapplied::default(),
            conflicts: self.conflicts.clone(),
        }
    }
}

/// Every decision a dry run shows, made over one survey by the functions
/// the real sync decides with, and nothing sent: `push_selection` and
/// `dir_selection` for the way up, `pull_selection` and the creating
/// pass's `selection::unclaimed` for the way down, `conflicts_among` for
/// what is held, and `preview_deletions` for the removal. `copies` is
/// None when the server's copies of the doomed rows could not be read;
/// every row is then listed. `absent_here` is the creating pass's
/// `--ignore-existing`, asked of this machine's tree.
pub(crate) fn preview_sync(
    no_history: crate::config::NoHistory,
    survey: &Survey,
    claimed: &[Vec<u8>],
    doomed: Vec<String>,
    doomed_dirs: Vec<String>,
    copies: Option<&crate::baseline::Copies>,
    absent_here: impl Fn(&str) -> bool,
) -> Result<Preview> {
    let base = survey.ancestors();
    let (held, mut push) = push_selection(no_history, &base, &survey.local, &survey.remote);
    let over_history = sent_without_history(&push, &base, &survey.local, &survey.remote)
        .into_iter()
        .cloned()
        .collect();
    let conflicts = conflicts_among(&held, &base, &survey.local, &survey.remote);
    push.extend(
        dir_selection(&survey.local_dirs, &survey.remote_dirs)
            .into_iter()
            .map(|d| format!("{d}/")),
    );
    push.sort();
    let (pull_held, refresh) =
        pull_selection(&survey.common.entries, &survey.local, &survey.remote);
    let excluded = crate::selection::Excludes::new(
        survey
            .plan
            .excludes
            .iter()
            .cloned()
            .chain(pull_held.iter().map(|p| p.as_bytes().to_vec())),
    );
    let created = crate::selection::unclaimed(
        survey.listing.as_deref().unwrap_or_default(),
        claimed,
        &excluded,
    )?;
    let (deletions, doomed_dirs) = match copies {
        Some(copies) => (
            preview_deletions(doomed, &survey.common, copies),
            spare_dirs_above(doomed_dirs, copies),
        ),
        None => (
            DeletionPreview {
                delete: doomed,
                ..Default::default()
            },
            doomed_dirs,
        ),
    };
    let mut pull: Vec<String> = refresh
        .into_iter()
        .chain(
            created
                .into_iter()
                .filter_map(|n| String::from_utf8(n).ok())
                .filter(|n| absent_here(n)),
        )
        .chain(
            deletions
                .home
                .into_iter()
                .filter(|n| !excluded.contains(n.as_bytes())),
        )
        .collect();
    pull.sort();
    pull.dedup();
    let mut delete = deletions.delete;
    delete.extend(doomed_dirs.into_iter().map(|d| format!("{d}/")));
    delete.sort();
    Ok(Preview {
        push,
        over_history,
        pull,
        delete,
        kept: deletions.kept,
        conflicts,
    })
}

/// One line of a dry run's report, by how it is shown.
#[derive(Debug, PartialEq)]
pub(crate) enum Said {
    Heading(String),
    Item(String),
    Warn(String),
}

/// A dry run's report, split from the printing so it is tested without a
/// terminal. `keep_local` and `keep_remote` are the resolution commands as
/// this project spells them.
pub(crate) fn preview_lines(preview: &Preview, keep_local: &str, keep_remote: &str) -> Vec<Said> {
    fn section(out: &mut Vec<Said>, heading: String, mark: &str, names: &[String]) {
        if names.is_empty() {
            return;
        }
        out.push(Said::Heading(heading));
        out.extend(names.iter().map(|p| Said::Item(format!("{mark} {p}"))));
    }
    let mut out = Vec::new();
    section(
        &mut out,
        format!("would push {} to the server:", preview.push.len()),
        "+",
        &preview.push,
    );
    section(
        &mut out,
        format!("would pull {} from the server:", preview.pull.len()),
        "<",
        &preview.pull,
    );
    section(
        &mut out,
        format!("would delete {} on the server:", preview.delete.len()),
        "-",
        &preview.delete,
    );
    // Said beside the deletions they are not.
    out.extend(preview.kept.iter().cloned().map(Said::Item));
    section(
        &mut out,
        format!(
            "would hold {} conflict(s), keeping both copies and choosing neither:",
            preview.conflicts.len()
        ),
        "!",
        &preview.conflicts,
    );
    if !preview.conflicts.is_empty() {
        out.push(Said::Item(format!(
            "settle a conflict with {keep_local} (send this machine's copy) or {keep_remote} (bring the server's home)"
        )));
    }
    out.extend(preview.over_history.iter().map(|p| {
        Said::Warn(format!(
            "sync: {p} — no shared history; a real sync sends the local copy over the server's (set [sync] no_history = \"hold\" to keep both instead)"
        ))
    }));
    out
}

/// What a dry run says of the doomed rows, split by the same judgements
/// as `judge_doomed` without retiring anything — a dry run writes nothing.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct DeletionPreview {
    /// The rows a real sync would delete.
    pub(crate) delete: Vec<String>,
    /// The rows whose server copy a real sync would bring home instead:
    /// changed on the server since they last agreed (`retire_moved`), or
    /// the server's own file under a send that never landed
    /// (`retire_never_landed`). Both claims are retired, so the pull's
    /// creating pass lands them.
    pub(crate) home: Vec<String>,
    /// A line for each row a real sync keeps, saying why.
    pub(crate) kept: Vec<String>,
}

/// The doomed rows as a real sync would judge them over `copies`. Split
/// from the printing for the reason `slipped_past_the_ignores` is.
pub(crate) fn preview_deletions(
    doomed: Vec<String>,
    common: &crate::baseline::State,
    copies: &crate::baseline::Copies,
) -> DeletionPreview {
    let (doomed, restructured, held) = split_verdicts(doomed, copies);
    let (foreign, doomed) = split_never_landed(doomed, common, &copies.remote);
    let (doomed, moved) = split_moved(doomed, common, &copies.remote);
    let kept = restructured
        .iter()
        .map(|p| format!("kept: {p} (the server changed the structure of its path: {}; ulak leaves it there and stops tracking it)", copies.structural[p]))
        .chain(held.iter().map(|p| {
            format!("kept: {p} (the server's copy cannot be read right now: {}; the next sync tries again)", copies.held[p].why)
        }))
        .chain(foreign.iter().map(|p| {
            format!("kept: {p} (ulak's own send of it never landed; the server's file comes home)")
        }))
        .chain(moved.iter().map(|p| {
            format!("kept: {p} (changed on the server since it was last synced; the server's copy comes home)")
        }))
        .collect();
    let mut home: Vec<String> = foreign.into_iter().chain(moved).collect();
    home.sort();
    DeletionPreview {
        delete: doomed,
        home,
        kept,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The report a dry run prints: one heading per kind with every name
    /// under it, the conflict hint spelled with this project's commands,
    /// and a warning per file a real sync would send over a server copy
    /// with no shared history. Nothing to do prints nothing but the
    /// summary.
    #[test]
    fn a_dry_run_report_names_each_kind_under_its_own_heading() {
        let preview = Preview {
            push: vec!["src/".into(), "src/a.rs".into()],
            over_history: vec!["src/a.rs".into()],
            pull: vec!["out.log".into()],
            delete: vec!["gone.rs".into()],
            kept: vec!["kept: moved.rs (changed on the server)".into()],
            conflicts: vec!["both.rs".into()],
        };
        let said = preview_lines(
            &preview,
            "ulak sync --keep-local PATH",
            "ulak sync --keep-remote PATH",
        );
        let item = |s: &str| Said::Item(s.to_string());
        let heading = |s: &str| Said::Heading(s.to_string());
        assert_eq!(
            said[..10],
            [
                heading("would push 2 to the server:"),
                item("+ src/"),
                item("+ src/a.rs"),
                heading("would pull 1 from the server:"),
                item("< out.log"),
                heading("would delete 1 on the server:"),
                item("- gone.rs"),
                item("kept: moved.rs (changed on the server)"),
                heading("would hold 1 conflict(s), keeping both copies and choosing neither:"),
                item("! both.rs"),
            ]
        );
        assert!(
            matches!(&said[10], Said::Item(l) if l.contains("ulak sync --keep-local PATH")
                && l.contains("ulak sync --keep-remote PATH")),
            "{said:?}"
        );
        assert!(
            matches!(&said[11], Said::Warn(l) if l.starts_with("sync: src/a.rs — no shared history")
                && l.contains("a real sync sends")),
            "{said:?}"
        );
        assert_eq!(said.len(), 12);
        assert!(preview_lines(&Preview::default(), "", "").is_empty());
    }
}
