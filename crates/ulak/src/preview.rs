use anyhow::Result;

use crate::sync::{
    Survey, SyncReport, conflicts_among, dir_selection, pull_selection, push_selection,
    sent_without_history, spare_dirs_above, split_moved, split_never_landed, split_verdicts,
};

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Preview {
    pub(crate) push: Vec<String>,
    pub(crate) over_history: Vec<String>,
    pub(crate) pull: Vec<String>,
    pub(crate) delete: Vec<String>,
    pub(crate) kept: Vec<String>,
    pub(crate) conflicts: Vec<String>,
}

impl Preview {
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

// Decides with the real sync's own functions and writes nothing.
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

#[derive(Debug, PartialEq)]
pub(crate) enum Said {
    Heading(String),
    Item(String),
    Warn(String),
}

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

#[derive(Debug, Default, PartialEq)]
pub(crate) struct DeletionPreview {
    pub(crate) delete: Vec<String>,
    pub(crate) home: Vec<String>,
    pub(crate) kept: Vec<String>,
}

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
