//! Conflict resolution: which copy a person chose to keep, and taking it.
//!
//! A person settles a held conflict by naming the copy to keep
//! (`ulak sync --keep-local/--keep-remote`, `Resolve`), and only then is
//! one chosen. `take_sides` judges every name before either leg moves a
//! byte and refuses the lot if one has not diverged on this survey (both
//! copies moved since they last agreed, or none is on record): any other
//! file already has a direction, and a deletion on either end is never a
//! conflict. A kept local copy goes through the one push with the
//! server copy AS SURVEYED standing in for its ancestor
//! (`Survey::overwrite`), so over the persistent channel it is guarded,
//! claimed and recorded like any send, and held again if the server
//! moved since (a lost or unavailable channel holds it rather than
//! downgrading to unguarded rsync; files that do not fit the channel,
//! such as > 1 MiB, still go via rsync with its concurrent-edit limit).
//! The stand-in is never written to the common record. A kept server copy comes home over the
//! channel alone and lands under the survey's local stamp (`take_theirs`);
//! the pull's `--update` would silently keep a newer local edit. Either
//! way the record advances only on a receipt or an observed agreement,
//! and a name it did not reach fails the command after the sync.
//!
//! A resolution is refused rather than previewed (`dry_run_refusal`):
//! choosing a copy changes both ends, which a dry run must not do.
//! sync.rs owns the survey and the push these choices feed.

use anyhow::Result;

use crate::config::Project;
use crate::footprint::Footprint;
use crate::ssh::Ssh;
use crate::sync::{Sent, Survey, channel_send};
use crate::ui::{self, fail};
use crate::walk;

/// The conflicts a person settled by naming the copy to keep:
/// `ulak sync --keep-local PATH` and `--keep-remote PATH`. Each name is
/// anchor-relative, as the conflict warning and `ulak status` print it.
/// Built only by `resolution`, so every name is normalized and no name
/// is on both sides.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Resolve {
    local: std::collections::BTreeSet<String>,
    remote: std::collections::BTreeSet<String>,
}

pub(crate) const KEEP_LOCAL: &str = "--keep-local";

pub(crate) const KEEP_REMOTE: &str = "--keep-remote";

/// The flags as typed, checked before anything connects: relative names
/// inside the project, one side per name, and never a preview.
pub fn resolution(keep_local: &[String], keep_remote: &[String], dry_run: bool) -> Result<Resolve> {
    let mut resolve = Resolve::default();
    for raw in keep_local {
        resolve.local.insert(conflict_name(KEEP_LOCAL, raw)?);
    }
    for raw in keep_remote {
        resolve.remote.insert(conflict_name(KEEP_REMOTE, raw)?);
    }
    if dry_run && !resolve.is_empty() {
        return Err(dry_run_refusal(resolve.flag()));
    }
    if let Some(both) = resolve.local.intersection(&resolve.remote).next() {
        return Err(
            fail!("{both} is named by both {KEEP_LOCAL} and {KEEP_REMOTE}")
                .now(format!(
                    "keep one copy of it: {KEEP_LOCAL} {both} sends this machine's, \
                     {KEEP_REMOTE} {both} brings the server's home"
                ))
                .into_err(),
        );
    }
    Ok(resolve)
}

/// A resolution changes both copies of a file, which a preview must not
/// do and cannot show truthfully.
pub(crate) fn dry_run_refusal(flag: &str) -> anyhow::Error {
    fail!("{flag} cannot be combined with --dry-run: choosing a copy is not previewed")
        .now("preview the rest of the sync with ulak sync --dry-run")
        .now(format!(
            "then settle the conflict with ulak sync {flag} PATH, which changes only the files it names"
        ))
        .into_err()
}

/// One typed name, spelled the way the survey keys it: `./a//b/` is
/// `a/b`. Absolute names and `..` are refused rather than resolved
/// against the working directory, because the name a conflict warning
/// prints is relative to the synchronized root, not to where it is typed.
fn conflict_name(flag: &str, raw: &str) -> Result<String> {
    use std::path::Component;
    let mut parts = Vec::new();
    for component in std::path::Path::new(raw).components() {
        match component {
            // Typed as a String, so every part is UTF-8 already.
            Component::Normal(part) => parts.push(part.to_str().unwrap_or_default().to_owned()),
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) => {
                return Err(fail!("{flag} {raw}: the path must be relative")
                    .now("name the file as the conflict warning or ulak status prints it, relative to the project's synchronized root")
                    .into_err());
            }
            Component::ParentDir => {
                return Err(fail!("{flag} {raw}: the path may not contain ..")
                    .now("name the file as the conflict warning or ulak status prints it, relative to the project's synchronized root")
                    .into_err());
            }
        }
    }
    if parts.is_empty() {
        return Err(fail!("{flag} {raw:?} names no file")
            .now("name the file as the conflict warning or ulak status prints it")
            .into_err());
    }
    Ok(parts.join("/"))
}

impl Resolve {
    pub fn is_empty(&self) -> bool {
        self.local.is_empty() && self.remote.is_empty()
    }

    /// The flag a refusal quotes: whichever was typed.
    pub(crate) fn flag(&self) -> &'static str {
        if self.local.is_empty() {
            KEEP_REMOTE
        } else {
            KEEP_LOCAL
        }
    }

    /// Every name with the flag that named it, in sorted order.
    fn named(&self) -> impl Iterator<Item = (&String, &'static str)> {
        self.local
            .iter()
            .map(|p| (p, KEEP_LOCAL))
            .chain(self.remote.iter().map(|p| (p, KEEP_REMOTE)))
    }

    /// A `[sync] protect` path is the server's alone: never sent, never
    /// brought home, so it can never be a conflict to settle.
    pub(crate) fn refuse_protected(&self, protect: &[String]) -> Result<()> {
        for (p, flag) in self.named() {
            if walk::protected(protect, p) {
                return Err(fail!("{flag} {p}: the path is under [sync] protect")
                    .now("protected paths belong to the server and never sync, so they cannot conflict")
                    .now("remove the entry from [sync] protect in ulak.toml first if this file should sync")
                    .into_err());
            }
        }
        Ok(())
    }

    /// The names whose conflict this sync settled, said by name; the
    /// rest are returned. Settled means recorded: the common record holds
    /// exactly the server copy the survey now knows, which only a
    /// confirmed send, a confirmed landing or an observed agreement
    /// writes (a conflict starts with the server copy away from the record).
    pub(crate) fn settled(&self, survey: &Survey, quiet: bool) -> Vec<String> {
        let mut unresolved = Vec::new();
        for (p, flag) in self.named() {
            let agreed = survey
                .remote
                .get(p)
                .and_then(Option::as_ref)
                .is_some_and(|r| survey.common.get(p) == Some(r));
            if !agreed {
                unresolved.push(p.clone());
            } else if !quiet {
                ui::ok(&format!(
                    "{p}: conflict resolved — kept {}",
                    if flag == KEEP_LOCAL {
                        "this machine's copy"
                    } else {
                        "the server's copy"
                    }
                ));
            }
        }
        unresolved
    }

    pub(crate) fn fail_unresolved(&self, unresolved: &[String], project: &Project) -> Result<()> {
        if unresolved.is_empty() {
            return Ok(());
        }
        let mut retry = vec!["sync"];
        for p in unresolved {
            retry.push(if self.local.contains(p) {
                KEEP_LOCAL
            } else {
                KEEP_REMOTE
            });
            retry.push(p.as_str());
        }
        Err(fail!(
            "the conflict in {} was not resolved; both copies are preserved",
            unresolved.join(", ")
        )
        .now("a copy changed while this sync ran; the warnings above name it")
        .now(format!(
            "try again: {}",
            crate::management::root_command(project, &retry)
        ))
        .into_err())
    }
}

/// Whether a side may be chosen for a name: both copies exist, differ,
/// and neither is the content they last agreed on — both moved since, or
/// none is on record. That is every conflict the push holds, and also a
/// divergence without history that `[sync] no_history = "send"` would
/// settle for the local copy. Anything else has a direction already,
/// and `unchosen` says which.
fn diverged(base: Option<&String>, local: &String, remote: &String) -> bool {
    local != remote && base != Some(local) && base != Some(remote)
}

/// The refusal for a name that is not diverged, saying what a plain sync
/// does with it, so the way out never undoes the copy that was asked for.
fn unchosen(flag: &str, p: &str, base: Option<&String>, local: &String) -> anyhow::Error {
    let plain = if base == Some(local) {
        "only the server changed it, so ulak sync without the flag brings the server's copy home"
    } else {
        "only this machine changed it, so ulak sync without the flag sends this machine's copy"
    };
    fail!("{flag} {p}: the file is not in conflict")
        .now(plain)
        .now("to keep the other copy instead, make it match by hand first")
        .into_err()
}

/// Settle the conflicts a person named, before either leg moves a byte.
///
/// Every name is judged first and one that is not a conflict refuses the
/// whole sync: a typo must not resolve half the list, and an unconflicted
/// file never needs a side chosen. A deletion on either end is never a
/// conflict (module header): the server's edit already wins over a local
/// deletion, and a pull never deletes a local file.
///
/// `--keep-local` names go into `Survey::overwrite`, so the ONE push
/// (`push_and_claim`) sends them guarded on the server copy as surveyed:
/// claimed, receipted and recorded like any other send, and held again if
/// the server moved since. `--keep-remote` names come home here, over the
/// channel only, and land through `stream::land` under the stamp the
/// survey read the local copy at. The pull's rsync refresh carries
/// `--update`, which would quietly keep a newer local edit, so it is not
/// a way home for a choice.
pub(crate) fn take_sides(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    resolve: &Resolve,
    survey: &mut Survey,
    doomed: &[String],
    channel: &mut Option<crate::stream::Client>,
) -> Result<()> {
    if resolve.is_empty() {
        return Ok(());
    }
    let mut overwrite = std::collections::BTreeMap::new();
    for (p, flag) in resolve.named() {
        let base = survey.common.get(p);
        let remote = survey.remote.get(p).and_then(Option::as_ref);
        let Some(local) = survey.local.get(p) else {
            return Err(if doomed.contains(p) {
                fail!("{flag} {p}: the file is deleted here, which is not a conflict")
                    .now("without the flag, ulak sync deletes the server copy, or brings it back when the server changed it since the last sync")
                    .now("to keep the server's copy, restore the file here before syncing")
                    .into_err()
            } else {
                fail!("{flag} {p}: not a file this project synchronizes")
                    .now("name the file as the conflict warning or ulak status prints it")
                    .now("files outside the Compose footprint or under [sync] exclude never conflict")
                    .into_err()
            });
        };
        let Some(local) = local.as_ref() else {
            return Err(
                fail!("{flag} {p}: the file disappeared here while ulak sync read it")
                    .now("run the command again once it is back")
                    .into_err(),
            );
        };
        let Some(remote) = remote else {
            return Err(fail!("{flag} {p}: the server has no copy, which is not a conflict")
                .now("without the flag, ulak sync sends this machine's copy back")
                .now("Ulak never deletes a local file; delete it yourself to keep the server's deletion")
                .into_err());
        };
        if local == remote {
            return Err(fail!("{flag} {p}: both copies already agree")
                .now("run ulak sync without the flag")
                .into_err());
        }
        if !diverged(base, local, remote) {
            return Err(unchosen(flag, p, base, local));
        }
        if flag == KEEP_LOCAL {
            overwrite.insert(p.clone(), remote.clone());
        }
    }
    let theirs: Vec<String> = resolve.remote.iter().cloned().collect();
    take_theirs(project, fp, ssh, survey, &theirs, channel)?;
    survey.overwrite = overwrite;
    Ok(())
}

/// Bring the server's copy of each conflicted name home, over the channel
/// alone (`take_sides`). A copy lands only while the server still holds
/// what the survey read and the local file still carries the survey's
/// stamp; either moving leaves both copies and the name unresolved. A
/// batch the channel cannot carry fails before anything lands.
fn take_theirs(
    project: &Project,
    fp: &Footprint,
    ssh: &Ssh,
    survey: &mut Survey,
    names: &[String],
    channel: &mut Option<crate::stream::Client>,
) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    let mut batch = crate::stream::Batch::new();
    if names.iter().any(|p| batch.read(p.clone()).is_none()) {
        return Err(fail!(
            "{KEEP_REMOTE} names {} files; one sync brings home at most 64",
            names.len()
        )
        .now("resolve them over several runs of ulak sync")
        .into_err());
    }
    let applied = match channel_send(project, ssh, channel, batch)? {
        Sent::Applied(applied) => applied,
        Sent::Refused(refused) => {
            let named: Vec<String> = refused
                .iter()
                .map(|(p, why)| format!("{p} ({why})"))
                .collect();
            return Err(fail!(
                "{KEEP_REMOTE} could not bring the server's copy home: {}",
                named.join(", ")
            )
            .now("only regular files up to 1 MiB come home this way")
            .now("copy the server's file over the local one yourself, then run ulak sync")
            .into_err());
        }
        Sent::Unavailable | Sent::Lost => {
            return Err(fail!(
                "{KEEP_REMOTE} needs the persistent transfer channel, which did not answer"
            )
            .now("nothing was brought home; run the command again")
            .into_err());
        }
    };
    let mut agreed = crate::baseline::Contents::new();
    for pulled in &applied.pulled {
        let surveyed = survey.remote.get(&pulled.path).and_then(Option::as_ref);
        if surveyed != Some(&pulled.content) {
            ui::warn(&format!(
                "{}: the server's copy changed since this sync compared it; both copies are preserved",
                pulled.path
            ));
            continue;
        }
        let Some(expected) = survey.cache.stamp_of(&pulled.path) else {
            ui::warn(&format!(
                "{}: the server's copy was not brought home — the local entry is not a regular file; both copies are preserved",
                pulled.path
            ));
            continue;
        };
        if crate::stream::land(&fp.anchor, pulled, Some(expected))?.is_some() {
            agreed.insert(pulled.path.clone(), Some(pulled.content.clone()));
        } else {
            // `land` names an unsafe path itself; a guard that no longer
            // holds is silent there.
            ui::warn(&format!(
                "{}: the server's copy was not brought home — the local copy changed since this sync compared it, or its path is not safe to write; both copies are preserved",
                pulled.path
            ));
        }
    }
    survey.common.record(agreed.clone())?;
    survey.local.extend(agreed.clone());
    survey.remote.extend(agreed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conflict_name_is_spelled_as_the_survey_keys_it_and_never_leaves_the_project() {
        let resolve = resolution(
            &["./src//a.rs/".into(), "src/a.rs".into()],
            &["b.rs".into()],
            false,
        )
        .unwrap();
        assert_eq!(
            resolve.named().collect::<Vec<_>>(),
            [
                (&"src/a.rs".to_string(), KEEP_LOCAL),
                (&"b.rs".to_string(), KEEP_REMOTE)
            ]
        );
        assert!(resolution(&[], &[], false).unwrap().is_empty());
        for (raw, why) in [
            ("/etc/passwd", "must be relative"),
            ("../sibling/a.rs", "may not contain .."),
            ("src/../../a.rs", "may not contain .."),
            (".", "names no file"),
            ("", "names no file"),
        ] {
            let refused = resolution(&[raw.into()], &[], false).unwrap_err();
            let said = ui::flatten(&refused);
            assert!(said.contains(why), "{raw:?}: {said}");
            assert!(said.contains("--keep-local"), "the flag as typed: {said}");
        }
    }

    #[test]
    fn one_file_cannot_keep_both_copies_and_a_choice_is_never_previewed() {
        let both = resolution(&["./a.rs".into()], &["a.rs".into()], false).unwrap_err();
        let said = ui::flatten(&both);
        assert!(
            said.contains("a.rs is named by both --keep-local and --keep-remote"),
            "{said}"
        );
        assert!(said.contains("now:"), "a next step: {said}");

        for (local, remote, flag) in [
            (vec!["a.rs".to_string()], vec![], "--keep-local"),
            (vec![], vec!["a.rs".to_string()], "--keep-remote"),
        ] {
            let said = ui::flatten(&resolution(&local, &remote, true).unwrap_err());
            assert!(
                said.contains(&format!("{flag} cannot be combined with --dry-run")),
                "{said}"
            );
            assert!(said.contains("ulak sync --dry-run"), "{said}");
        }
        assert!(
            resolution(&[], &[], true).unwrap().is_empty(),
            "a plain preview is still a preview"
        );
    }

    #[test]
    fn a_protected_path_is_never_a_conflict_to_settle() {
        let protect = vec!["data/".to_string()];
        let inside = resolution(&[], &["data/db.sqlite".into()], false).unwrap();
        let said = ui::flatten(&inside.refuse_protected(&protect).unwrap_err());
        assert!(
            said.contains("--keep-remote data/db.sqlite: the path is under [sync] protect"),
            "{said}"
        );
        let outside = resolution(&["src/a.rs".into()], &[], false).unwrap();
        outside.refuse_protected(&protect).unwrap();
    }
}
