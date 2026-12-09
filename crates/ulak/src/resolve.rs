use anyhow::Result;

use crate::config::Project;
use crate::footprint::Footprint;
use crate::ssh::Ssh;
use crate::sync::{Sent, Survey, channel_send};
use crate::ui::{self, fail};
use crate::walk;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Resolve {
    local: std::collections::BTreeSet<String>,
    remote: std::collections::BTreeSet<String>,
}

pub(crate) const KEEP_LOCAL: &str = "--keep-local";

pub(crate) const KEEP_REMOTE: &str = "--keep-remote";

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

pub(crate) fn dry_run_refusal(flag: &str) -> anyhow::Error {
    fail!("{flag} cannot be combined with --dry-run: choosing a copy is not previewed")
        .now("preview the rest of the sync with ulak sync --dry-run")
        .now(format!(
            "then settle the conflict with ulak sync {flag} PATH, which changes only the files it names"
        ))
        .into_err()
}

// Relative to the synchronized root, not the cwd: absolute names and `..` are refused.
fn conflict_name(flag: &str, raw: &str) -> Result<String> {
    use std::path::Component;
    let mut parts = Vec::new();
    for component in std::path::Path::new(raw).components() {
        match component {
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

    pub(crate) fn flag(&self) -> &'static str {
        if self.local.is_empty() {
            KEEP_REMOTE
        } else {
            KEEP_LOCAL
        }
    }

    fn named(&self) -> impl Iterator<Item = (&String, &'static str)> {
        self.local
            .iter()
            .map(|p| (p, KEEP_LOCAL))
            .chain(self.remote.iter().map(|p| (p, KEEP_REMOTE)))
    }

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

    // Settled means recorded: only a confirmed send, landing or observed agreement writes it.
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

fn diverged(base: Option<&String>, local: &String, remote: &String) -> bool {
    local != remote && base != Some(local) && base != Some(remote)
}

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

// --keep-remote comes home over the channel only: the pull's rsync `--update` would keep
// a newer local edit.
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

// Lands only while the server holds what was surveyed and the local stamp is unchanged.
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
