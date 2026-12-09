//! File selection: protect > include > exclude > .dockerignore > keep, as literal rsync excludes.

use std::path::Path;

use anyhow::{Context, Result};
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::config::SyncCfg;
use crate::dockerignore::{BuildFilter, Verdict};

/// `.git` is unanchored so nested checkouts never push history. The globs match
/// bridge.rs's mid-write scratch names, which carry a pid or the destination's name.
const BUILTIN_EXCLUDE: &[&str] = &[
    ".git",
    ".DS_Store",
    ".ulak-partial",
    ".ulak-cp-*",
    "*.ulak-partial",
];

#[derive(Debug, Default)]
pub struct WalkReport {
    pub excludes: Vec<Vec<u8>>,
    pub bad_names: Vec<String>,
    pub kept: Vec<Vec<u8>>,
    pub kept_dirs: Vec<Vec<u8>>,
}

impl WalkReport {
    #[cfg(test)]
    pub fn kept_files(&self) -> usize {
        self.kept.len()
    }
}

pub fn plan_in(
    anchor: &Path,
    scope: &Path,
    cfg: &SyncCfg,
    build: &BuildFilter,
) -> Result<WalkReport> {
    let exclude_matcher = build_matcher(anchor, BUILTIN_EXCLUDE.iter().copied(), &cfg.exclude)?;
    let include_matcher = build_matcher(anchor, [], &cfg.include)?;
    let protect: Vec<String> = cfg
        .protect
        .iter()
        .filter_map(|p| protect_entry(p))
        .collect();

    let rel_scope = scope.strip_prefix(anchor).unwrap_or(Path::new(""));
    let mut report = WalkReport::default();
    let (entry, included) = entry_of(
        &exclude_matcher,
        &include_matcher,
        &protect,
        &cfg.include,
        rel_scope,
    );
    let unnarrowed = BuildFilter::default();
    let build = if included { &unnarrowed } else { build };
    match entry {
        Entry::Walk => walk_dir(
            anchor,
            rel_scope,
            &exclude_matcher,
            &include_matcher,
            &protect,
            &cfg.include,
            build,
            &mut report,
        )?,
        Entry::Reached => walk_excluded_dir(
            anchor,
            rel_scope,
            &exclude_matcher,
            &include_matcher,
            &protect,
            &cfg.include,
            &mut report,
        )?,
        Entry::Dropped => report.excludes.push(rel_bytes(rel_scope)),
        Entry::Protected => {}
    }
    Ok(report)
}

#[derive(Debug, PartialEq, Eq)]
enum Entry {
    Walk,
    Reached,
    Dropped,
    Protected,
}

fn entry_of(
    exclude: &Gitignore,
    include: &Gitignore,
    protect: &[String],
    include_lines: &[String],
    rel_scope: &Path,
) -> (Entry, bool) {
    let mut entry = Entry::Walk;
    let mut below_include = false;
    let mut partial = std::path::PathBuf::new();
    for comp in rel_scope.components() {
        partial.push(comp);
        if protect
            .iter()
            .any(|p| protect_covers(p, &partial.to_string_lossy()))
        {
            return (Entry::Protected, below_include);
        }
        let included = matches!(include.matched(&partial, true), Match::Ignore(_));
        let excluded = matches!(exclude.matched(&partial, true), Match::Ignore(_));
        below_include |= included;
        entry = if included || (entry == Entry::Walk && !excluded) {
            Entry::Walk
        } else if include_reaches_into(include_lines, &partial.to_string_lossy()) {
            Entry::Reached
        } else {
            return (Entry::Dropped, below_include);
        };
    }
    (entry, below_include)
}

pub fn is_ignored(anchor: &Path, path: &Path, cfg: &SyncCfg, build: &BuildFilter) -> Result<bool> {
    let Ok(rel) = path.strip_prefix(anchor) else {
        return Ok(false);
    };
    let exclude = build_matcher(anchor, BUILTIN_EXCLUDE.iter().copied(), &cfg.exclude)?;
    let include = build_matcher(anchor, [], &cfg.include)?;
    let protect: Vec<String> = cfg
        .protect
        .iter()
        .filter_map(|p| protect_entry(p))
        .collect();

    let mut dir = anchor.to_path_buf();
    let mut partial = std::path::PathBuf::new();
    let mut below_include = false;
    let mut reached = false;
    let comps: Vec<_> = rel.components().collect();
    for (i, comp) in comps.iter().enumerate() {
        partial.push(comp);
        dir.push(comp);
        let deeper_to_go = i + 1 < comps.len();
        let is_dir = deeper_to_go || dir.is_dir();
        let rel_str = partial.to_string_lossy();

        // Mirrors `walk_dir`'s precedence and reach; the two must agree.
        if protect.iter().any(|p| protect_covers(p, &rel_str)) {
            return Ok(true);
        }
        if matches!(include.matched(&partial, is_dir), Match::Ignore(_)) {
            below_include |= is_dir;
            reached = false;
            continue;
        }
        let dropped = reached
            || matches!(exclude.matched(&partial, is_dir), Match::Ignore(_))
            || (!below_include
                && matches!(
                    build.verdict(&dir, is_dir),
                    Verdict::Drop { descend: false }
                ));
        if dropped {
            if is_dir && include_reaches_into(&cfg.include, &rel_str) {
                reached = true;
                continue;
            }
            return Ok(true);
        }
    }
    Ok(false)
}

/// Also asked by `sync::checked_plan` for files named one by one, which never pass
/// through `walk_dir`.
pub fn protected(protect: &[String], rel: &str) -> bool {
    protect
        .iter()
        .filter_map(|p| protect_entry(p))
        .any(|p| protect_covers(&p, rel))
}

/// A leading `/` is stripped, not refused: left in, it matched no path and the
/// protection silently named nothing.
pub fn protect_entry(raw: &str) -> Option<String> {
    let parts: Vec<&str> = raw
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    (!parts.is_empty()).then(|| parts.join("/"))
}

pub fn protect_covers(entry: &str, rel: &str) -> bool {
    rel.strip_prefix(entry)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Rules are written from `base` and respelled from the anchor once; the folders
/// between them get `!` lines so no rule judges the folder it is written from.
pub fn rebase(cfg: &SyncCfg, base: &Path, anchor: &Path) -> SyncCfg {
    if !base.starts_with(anchor) && !anchor.starts_with(base) {
        return cfg.clone();
    }
    let patterns = |lines: &[String]| {
        lines
            .iter()
            .filter_map(|line| rebase_pattern(line, base, anchor))
            .collect::<Vec<_>>()
    };
    let mut exclude = patterns(&cfg.exclude);
    exclude.extend(writing_folders(base, anchor).map(|rel| format!("!/{}/", escape_glob(&rel))));
    SyncCfg {
        exclude,
        include: patterns(&cfg.include),
        protect: cfg
            .protect
            .iter()
            .filter_map(|entry| rebase_protect(entry, base, anchor))
            .collect(),
        max_delete: cfg.max_delete,
        no_history: cfg.no_history,
    }
}

pub fn as_written(base: &Path, anchor: &Path, rel: &str) -> String {
    if !base.starts_with(anchor) && !anchor.starts_with(base) {
        return rel.to_string();
    }
    let target = anchor.join(rel);
    let mut from = base.to_path_buf();
    let mut up = String::new();
    while !target.starts_with(&from) {
        if !from.pop() {
            return rel.to_string();
        }
        up.push_str("../");
    }
    match target.strip_prefix(&from).ok().and_then(Path::to_str) {
        Some(down) => format!("{up}{down}"),
        None => rel.to_string(),
    }
}

fn rebase_protect(entry: &str, base: &Path, anchor: &Path) -> Option<String> {
    let mut at = base.to_path_buf();
    for part in entry.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                at.pop();
            }
            name => at.push(name),
        }
    }
    if base.starts_with(&at) {
        return None;
    }
    match at.strip_prefix(anchor).ok()?.to_str() {
        Some("") => None,
        Some(rel) => Some(rel.to_string()),
        None => protect_entry(entry),
    }
}

fn rebase_pattern(line: &str, base: &Path, anchor: &Path) -> Option<String> {
    if line.starts_with('#') || line.trim().is_empty() {
        return Some(line.to_string());
    }
    let (bang, body) = match line.strip_prefix('!') {
        Some(rest) => ("!", rest),
        None => ("", line),
    };
    let (rooted, body) = match body.strip_prefix('/') {
        Some(rest) => (true, rest),
        None => (false, body),
    };
    let core = body.trim_end();
    let core = core.strip_suffix('/').unwrap_or(core);
    if (!rooted && !core.contains('/')) || core == "**" || core.starts_with("**/") {
        return Some(line.to_string());
    }

    let mut at = base.to_path_buf();
    let mut rest = body;
    loop {
        rest = rest.trim_start_matches('/');
        if let Some(r) = rest.strip_prefix("../") {
            at.pop();
            rest = r;
        } else if rest == ".." {
            at.pop();
            rest = "";
        } else if let Some(r) = rest.strip_prefix("./") {
            rest = r;
        } else if rest == "." {
            rest = "";
        } else {
            break;
        }
    }

    let prefix = if let Ok(below) = at.strip_prefix(anchor) {
        let Some(below) = below.to_str() else {
            return Some(line.to_string());
        };
        below.to_string()
    } else {
        let above = anchor.strip_prefix(&at).ok()?;
        for name in above.components() {
            let (head, tail) = rest.split_once('/')?;
            if head == "**" {
                rest = tail;
                if rest.trim_end().trim_end_matches('/').is_empty() {
                    return None;
                }
                return Some(format!("{bang}/**/{rest}"));
            }
            if !name
                .as_os_str()
                .to_str()
                .is_some_and(|name| names(head, name))
            {
                return None;
            }
            rest = tail;
        }
        String::new()
    };
    if rest.trim_end().trim_end_matches('/').is_empty() {
        return None;
    }
    let mut out = format!("{bang}/{}", escape_glob(&prefix));
    if !prefix.is_empty() {
        out.push('/');
    }
    out.push_str(rest);
    Some(out)
}

fn names(glob: &str, name: &str) -> bool {
    if !glob.contains(['*', '?', '[', '{', '\\']) {
        return glob == name;
    }
    let mut b = GitignoreBuilder::new("/");
    b.add_line(None, &format!("/{glob}")).is_ok()
        && b.build()
            .is_ok_and(|m| m.matched(Path::new("/").join(name), true).is_ignore())
}

fn escape_glob(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if matches!(c, '\\' | '*' | '?' | '[' | ']' | '{' | '}') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn writing_folders<'a>(base: &'a Path, anchor: &'a Path) -> impl Iterator<Item = String> + 'a {
    let mut partial = std::path::PathBuf::new();
    base.strip_prefix(anchor)
        .into_iter()
        .flat_map(Path::components)
        .filter_map(move |c| {
            partial.push(c);
            partial.to_str().map(str::to_string)
        })
}

fn build_matcher<'a>(
    root: &Path,
    builtin: impl IntoIterator<Item = &'a str>,
    lines: &[String],
) -> Result<Gitignore> {
    let mut b = GitignoreBuilder::new(root);
    for line in builtin {
        b.add_line(None, line).context("bad builtin pattern")?;
    }
    for line in lines {
        b.add_line(None, line)
            .with_context(|| format!("bad pattern in ulak config: {line:?}"))?;
    }
    Ok(b.build()?)
}

#[allow(clippy::too_many_arguments)]
fn walk_dir(
    root: &Path,
    rel_dir: &Path,
    exclude: &Gitignore,
    include: &Gitignore,
    protect: &[String],
    include_lines: &[String],
    build: &BuildFilter,
    report: &mut WalkReport,
) -> Result<()> {
    let abs_dir = root.join(rel_dir);
    let mut entries = read_dir_entries(&abs_dir)?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let name = entry.file_name();
        let rel = rel_dir.join(&name);
        // Symlinks are leaves: rsync copies them as links, never follows.
        let file_type = entry
            .file_type()
            .with_context(|| format!("cannot stat {}", entry.path().display()))?;
        let is_dir = file_type.is_dir() && !file_type.is_symlink();

        let rel_str = rel.to_string_lossy();

        if protect.iter().any(|p| protect_covers(p, &rel_str)) {
            continue;
        }

        if matches!(include.matched(&rel, is_dir), Match::Ignore(_)) {
            if is_dir {
                keep_dir(&rel, report);
                walk_dir(
                    root,
                    &rel,
                    exclude,
                    include,
                    protect,
                    include_lines,
                    &BuildFilter::default(),
                    report,
                )?;
            } else {
                keep_file(&rel, report);
            }
            continue;
        }

        if matches!(exclude.matched(&rel, is_dir), Match::Ignore(_)) {
            if is_dir && include_reaches_into(include_lines, &rel_str) {
                walk_excluded_dir(root, &rel, exclude, include, protect, include_lines, report)?;
            } else {
                report.excludes.push(rel_bytes(&rel));
            }
            continue;
        }

        // A dropped directory is still entered when something inside may be wanted,
        // as docker's own tar walker does.
        if let Verdict::Drop { descend } = build.verdict(&abs_dir.join(&name), is_dir)
            && !(is_dir && descend)
        {
            if is_dir && include_reaches_into(include_lines, &rel_str) {
                walk_excluded_dir(root, &rel, exclude, include, protect, include_lines, report)?;
            } else {
                report.excludes.push(rel_bytes(&rel));
            }
            continue;
        }

        if is_dir {
            keep_dir(&rel, report);
            walk_dir(
                root,
                &rel,
                exclude,
                include,
                protect,
                include_lines,
                build,
                report,
            )?;
        } else {
            keep_file(&rel, report);
        }
    }
    Ok(())
}

fn walk_excluded_dir(
    root: &Path,
    rel_dir: &Path,
    exclude: &Gitignore,
    include: &Gitignore,
    protect: &[String],
    include_lines: &[String],
    report: &mut WalkReport,
) -> Result<()> {
    let abs_dir = root.join(rel_dir);
    let mut entries = read_dir_entries(&abs_dir)?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let rel = rel_dir.join(entry.file_name());
        let file_type = entry
            .file_type()
            .with_context(|| format!("cannot stat {}", entry.path().display()))?;
        let is_dir = file_type.is_dir() && !file_type.is_symlink();
        let rel_str = rel.to_string_lossy();

        if protect.iter().any(|p| protect_covers(p, &rel_str)) {
            continue;
        }

        if matches!(include.matched(&rel, is_dir), Match::Ignore(_)) {
            if is_dir {
                keep_dir(&rel, report);
                walk_dir(
                    root,
                    &rel,
                    exclude,
                    include,
                    protect,
                    include_lines,
                    &BuildFilter::default(),
                    report,
                )?;
            } else {
                keep_file(&rel, report);
            }
        } else if is_dir && include_reaches_into(include_lines, &rel_str) {
            walk_excluded_dir(root, &rel, exclude, include, protect, include_lines, report)?;
        } else {
            report.excludes.push(rel_bytes(&rel));
        }
    }
    Ok(())
}

fn read_dir_entries(abs_dir: &Path) -> Result<Vec<std::fs::DirEntry>> {
    let listed: std::io::Result<Vec<_>> = match std::fs::read_dir(abs_dir) {
        Ok(iter) => iter.collect(),
        Err(e) => Err(e),
    };
    listed.map_err(|e| {
        crate::ui::fail!("cannot read directory {}: {e}", abs_dir.display())
            .now("check its permissions, or exclude it in ulak.toml [sync] exclude")
            .into_err()
    })
}

/// Only anchored patterns reach inside; a bare name like `.env` would descend into
/// every node_modules-sized tree.
fn include_reaches_into(include_lines: &[String], rel_dir: &str) -> bool {
    include_lines.iter().any(|raw| {
        let line = raw.trim_end_matches('/');
        let body = line.strip_prefix('/').unwrap_or(line);
        let anchored = line.starts_with('/') || body.contains('/');
        if !anchored {
            return false;
        }
        let prefix = literal_head(body);
        let dir_slash = format!("{rel_dir}/");
        prefix.starts_with(&dir_slash) || dir_slash.starts_with(&prefix)
    })
}

fn literal_head(pattern: &str) -> String {
    let mut out = String::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(next) => out.push(next),
                None => break,
            },
            '*' | '?' | '[' | '{' => break,
            c => out.push(c),
        }
    }
    out
}

/// An unescaped `[` would make a protected dir a character class and void protection.
pub fn rsync_filter_pattern(path: &str) -> String {
    String::from_utf8(rsync_exclude_pattern(path.as_bytes()))
        .expect("escaping only inserts ASCII backslashes")
}

fn keep_file(rel: &Path, report: &mut WalkReport) {
    match rel.to_str() {
        Some(s) if !s.contains(['\n', '\r']) => report.kept.push(rel_bytes(rel)),
        Some(s) => report.bad_names.push(s.escape_default().to_string()),
        None => report
            .bad_names
            .push(rel.to_string_lossy().into_owned() + " (non-UTF8 name)"),
    }
}

/// Recorded at the descent, never for the scope root: a missing footprint root is
/// docker's to recreate, not ulak's to delete.
fn keep_dir(rel: &Path, report: &mut WalkReport) {
    if let Some(s) = rel.to_str()
        && !s.contains(['\n', '\r'])
        && !s.is_empty()
    {
        report.kept_dirs.push(rel_bytes(rel));
    }
}

fn rel_bytes(rel: &Path) -> Vec<u8> {
    rel.as_os_str().as_encoded_bytes().to_vec()
}

/// rsync treats backslash as an escape only when the pattern has a wildcard.
pub fn rsync_exclude_pattern(rel: &[u8]) -> Vec<u8> {
    let mut out = vec![b'/'];
    if rel.iter().any(|b| matches!(b, b'*' | b'?' | b'[')) {
        for &b in rel {
            if matches!(b, b'*' | b'?' | b'[' | b'\\') {
                out.push(b'\\');
            }
            out.push(b);
        }
    } else {
        out.extend_from_slice(rel);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn cfg(exclude: &[&str], include: &[&str], protect: &[&str]) -> SyncCfg {
        SyncCfg {
            exclude: exclude.iter().map(|s| s.to_string()).collect(),
            include: include.iter().map(|s| s.to_string()).collect(),
            protect: protect.iter().map(|s| s.to_string()).collect(),
            max_delete: crate::config::DeleteBudget::Limit(25),
            no_history: crate::config::NoHistory::Send,
        }
    }

    fn touch(root: &Path, rel: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, b"x").unwrap();
    }

    fn plan(root: &Path, cfg: &SyncCfg) -> WalkReport {
        plan_in(root, root, cfg, &BuildFilter::default()).unwrap()
    }

    fn excludes_as_strings(r: &WalkReport) -> Vec<String> {
        let mut v: Vec<String> = r
            .excludes
            .iter()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect();
        v.sort();
        v
    }

    fn kept_as_strings(r: &WalkReport) -> Vec<String> {
        let mut v: Vec<String> = r
            .kept
            .iter()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn a_gitignore_has_no_say_in_what_travels() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(root, "keep.txt");
        touch(root, ".env");
        touch(root, "node_modules/pkg/big.js");
        touch(root, "sub/target/out.bin");
        touch(root, "sub/src.rs");
        fs::write(root.join(".gitignore"), "node_modules/\n.env\n*\n").unwrap();
        fs::write(root.join("sub/.gitignore"), "target/\n").unwrap();

        let report = plan(root, &cfg(&[], &[], &[]));
        assert!(
            report.excludes.is_empty(),
            "{:?}",
            excludes_as_strings(&report)
        );
        assert_eq!(
            kept_as_strings(&report),
            vec![
                ".env",
                ".gitignore",
                "keep.txt",
                "node_modules/pkg/big.js",
                "sub/.gitignore",
                "sub/src.rs",
                "sub/target/out.bin",
            ]
        );
        assert!(report.bad_names.is_empty());
    }

    #[test]
    fn an_exclude_keeps_paths_local_and_an_include_takes_one_back() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(root, "keep.txt");
        touch(root, ".env");
        touch(root, "node_modules/pkg/big.js");
        touch(root, "sub/target/out.bin");
        touch(root, "sub/src.rs");

        let report = plan(
            root,
            &cfg(&["node_modules/", ".env", "target/"], &[".env"], &[]),
        );
        assert_eq!(
            excludes_as_strings(&report),
            vec!["node_modules".to_string(), "sub/target".to_string()]
        );
        assert_eq!(
            kept_as_strings(&report),
            vec![".env", "keep.txt", "sub/src.rs"]
        );
    }

    #[test]
    fn an_exclude_negation_takes_a_file_back() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(root, "logs/app.log");
        touch(root, "logs/KEEP.log");

        let report = plan(root, &cfg(&["*.log", "!KEEP.log"], &[], &[]));
        assert_eq!(
            excludes_as_strings(&report),
            vec!["logs/app.log".to_string()]
        );
        assert_eq!(kept_as_strings(&report), vec!["logs/KEEP.log"]);
    }

    #[test]
    fn a_protect_entry_covers_its_own_subtree_however_it_was_spelled() {
        for spelling in [
            vec!["data".to_string()],
            vec!["data/".to_string()],
            vec!["./data".to_string()],
            vec!["./data/".to_string()],
            vec!["/data".to_string()],
            vec!["/data/".to_string()],
            vec!["//data".to_string()],
        ] {
            assert!(protected(&spelling, "data"), "{spelling:?}");
            assert!(protected(&spelling, "data/config.json"), "{spelling:?}");
            assert!(protected(&spelling, "data/pg/base/1"), "{spelling:?}");
            assert!(!protected(&spelling, "data2"), "{spelling:?}");
            assert!(!protected(&spelling, "data2/x"), "{spelling:?}");
            assert!(!protected(&spelling, "code.py"), "{spelling:?}");
        }
        assert!(!protected(&["".to_string(), "/".to_string()], "anything"));
        assert!(!protected(&[], "anything"));
    }

    #[test]
    fn protect_paths_are_never_visited() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(root, "data/db.sqlite");
        touch(root, "code.py");

        let report = plan(root, &cfg(&[], &[], &["data/"]));
        assert!(excludes_as_strings(&report).is_empty());
        assert_eq!(report.kept_files(), 1);
    }

    #[test]
    fn directories_are_reported_so_they_can_be_retired() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(root, "site/deep/page.html");
        std::fs::create_dir_all(root.join("site/hollow")).unwrap();
        touch(root, "data/db.sqlite");
        touch(root, "big/blob.bin");

        let report = plan(root, &cfg(&["big/"], &[], &["data/"]));
        let dirs: Vec<String> = report
            .kept_dirs
            .iter()
            .map(|d| String::from_utf8_lossy(d).into_owned())
            .collect();
        assert_eq!(
            dirs,
            vec!["site", "site/deep", "site/hollow"],
            "an empty directory counts; a protected one and an excluded one do not, \
             and the scope root is docker's to recreate, not ulak's to retire"
        );
    }

    #[test]
    fn config_excludes_and_builtins_apply() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(root, ".git/HEAD");
        touch(root, ".DS_Store");
        touch(root, "big/blob.bin");
        touch(root, "app.js");

        let report = plan(root, &cfg(&["big/"], &[], &[]));
        assert_eq!(
            excludes_as_strings(&report),
            vec![
                ".DS_Store".to_string(),
                ".git".to_string(),
                "big".to_string()
            ]
        );
        assert_eq!(report.kept_files(), 1);
    }

    #[test]
    fn ulaks_own_scratch_is_never_synced_under_any_of_its_names() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(root, ".ulak-cp-4711-0a1b2c3d/payload/inner.txt");
        touch(root, "dist/api.tar.ulak-partial");
        touch(root, "dist/api.tar");
        touch(root, "app.js");

        let report = plan(root, &cfg(&[], &[], &[]));
        assert_eq!(
            excludes_as_strings(&report),
            vec![
                ".ulak-cp-4711-0a1b2c3d".to_string(),
                "dist/api.tar.ulak-partial".to_string()
            ]
        );
        assert_eq!(report.kept_files(), 2, "app.js and the finished api.tar");
    }

    #[test]
    fn include_reaches_into_excluded_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(root, "secrets/prod.env");
        touch(root, "secrets/junk.tmp");

        let report = plan(root, &cfg(&["secrets/"], &["secrets/prod.env"], &[]));
        assert_eq!(
            excludes_as_strings(&report),
            vec!["secrets/junk.tmp".to_string()]
        );
        assert_eq!(kept_as_strings(&report), vec!["secrets/prod.env"]);
    }

    #[test]
    fn an_exclude_keeps_a_mounted_directory_itself_local() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for rel in [
            "logs/app.log",
            "src/main.rs",
            "secrets/prod.env",
            "secrets/junk.tmp",
            "vendor/lib/a.rs",
            "vendor/other/b.rs",
        ] {
            touch(root, rel);
        }
        let rules = cfg(
            &["logs/", "secrets/", "vendor/"],
            &["secrets/prod.env", "vendor/lib/"],
            &[],
        );
        let none = BuildFilter::default();
        let walk = |scope: &str| plan_in(root, &root.join(scope), &rules, &none).unwrap();

        let logs = walk("logs");
        assert_eq!(excludes_as_strings(&logs), vec!["logs".to_string()]);
        assert!(logs.kept.is_empty());
        assert!(is_ignored(root, &root.join("logs"), &rules, &none).unwrap());
        assert_eq!(kept_as_strings(&walk("src")), vec!["src/main.rs"]);
        let secrets = walk("secrets");
        assert_eq!(
            excludes_as_strings(&secrets),
            vec!["secrets/junk.tmp".to_string()]
        );
        assert_eq!(kept_as_strings(&secrets), vec!["secrets/prod.env"]);
        assert_eq!(
            kept_as_strings(&walk("vendor/lib")),
            vec!["vendor/lib/a.rs"]
        );
        assert_eq!(
            excludes_as_strings(&walk("vendor/other")),
            vec!["vendor/other".to_string()]
        );

        let mut roots = WalkReport::default();
        for scope in ["logs", "secrets", "src", "vendor/lib", "vendor/other"] {
            let part = walk(scope);
            roots.excludes.extend(part.excludes);
            roots.kept.extend(part.kept);
        }
        let whole = plan(root, &rules);
        assert_eq!(excludes_as_strings(&roots), excludes_as_strings(&whole));
        assert_eq!(kept_as_strings(&roots), kept_as_strings(&whole));

        for (rel, swallowed) in [
            ("logs", true),
            ("src", false),
            ("secrets", false),
            ("secrets/prod.env", false),
            ("secrets/junk.tmp", true),
            ("vendor", false),
            ("vendor/lib", false),
            ("vendor/lib/a.rs", false),
            ("vendor/other", true),
            ("vendor/other/b.rs", true),
        ] {
            assert_eq!(
                is_ignored(root, &root.join(rel), &rules, &none).unwrap(),
                swallowed,
                "{rel}"
            );
            let travels = whole.kept.iter().any(|k| {
                let k = String::from_utf8_lossy(k);
                k == rel || k.starts_with(&format!("{rel}/"))
            });
            assert_eq!(travels, !swallowed, "{rel} as the walk sees it");
        }
    }

    #[test]
    fn protect_outranks_an_include_that_reaches_into_an_excluded_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(root, "storage/db/live.json");
        touch(root, "storage/cache/a.json");
        touch(root, "storage/junk.bin");
        let rules = cfg(&["storage/"], &["storage/**/*.json"], &["storage/db/"]);
        let none = BuildFilter::default();

        let whole = plan(root, &rules);
        assert_eq!(kept_as_strings(&whole), vec!["storage/cache/a.json"]);
        assert_eq!(
            excludes_as_strings(&whole),
            vec!["storage/junk.bin".to_string()]
        );
        let storage = plan_in(root, &root.join("storage"), &rules, &none).unwrap();
        assert_eq!(kept_as_strings(&storage), vec!["storage/cache/a.json"]);
        let db = plan_in(root, &root.join("storage/db"), &rules, &none).unwrap();
        assert!(
            db.kept.is_empty() && db.excludes.is_empty(),
            "a protected root is neither walked nor named: {:?}",
            kept_as_strings(&db)
        );
    }

    #[test]
    fn wildcard_include_reaches_into_excluded_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(root, "config/prod.env");
        touch(root, "config/junk.tmp");

        let report = plan(root, &cfg(&["config/"], &["config/*.env"], &[]));
        assert_eq!(
            excludes_as_strings(&report),
            vec!["config/junk.tmp".to_string()]
        );
    }

    #[test]
    fn bare_name_include_does_not_force_descend() {
        assert!(!include_reaches_into(&[".env".into()], "node_modules"));
        assert!(include_reaches_into(
            &["**/prod.env".into()],
            "node_modules"
        ));
        assert!(include_reaches_into(&["config/*.env".into()], "config"));
        assert!(!include_reaches_into(&["config/*.env".into()], "dist"));
        assert!(include_reaches_into(
            &["/secrets/prod.env".into()],
            "secrets"
        ));
    }

    #[test]
    fn nested_git_dirs_are_excluded() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(root, ".git/HEAD");
        touch(root, "vendor/dep/.git/HEAD");
        touch(root, "vendor/dep/lib.rs");

        let report = plan(root, &cfg(&[], &[], &[]));
        assert_eq!(
            excludes_as_strings(&report),
            vec![".git".to_string(), "vendor/dep/.git".to_string()]
        );
    }

    fn context(root: &Path) -> crate::dockerignore::BuildContext {
        crate::dockerignore::BuildContext {
            root: root.to_path_buf(),
            dockerfile: None,
        }
    }

    #[test]
    fn a_build_contexts_dockerignore_narrows_what_travels() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(root, "app/main.rs");
        touch(root, "junk/big.bin");
        touch(root, "stray.zip");
        fs::write(root.join(".dockerignore"), "*\n!app\n").unwrap();

        let build = BuildFilter::new(&[context(root)], &[]);
        let report = plan_in(root, root, &cfg(&[], &[], &[]), &build).unwrap();

        assert_eq!(
            excludes_as_strings(&report),
            vec!["junk".to_string(), "stray.zip".to_string()],
            "a dropped directory is ONE exclude line, so rsync never descends"
        );
        let kept: Vec<String> = report
            .kept
            .iter()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect();
        assert_eq!(
            kept,
            vec![".dockerignore".to_string(), "app/main.rs".to_string()],
            "the ignore file itself always travels — the server's build reads it"
        );
    }

    #[test]
    fn a_mounted_path_overrides_the_dockerignore() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(root, "app/main.rs");
        touch(root, "app-core-be/listeners.yml");
        touch(root, "app-core-be/src/Bulk.java");
        fs::write(root.join(".dockerignore"), "*\n!app\n").unwrap();

        let mount = root.join("app-core-be/listeners.yml");
        let build = BuildFilter::new(&[context(root)], &[mount]);
        let report = plan_in(root, root, &cfg(&[], &[], &[]), &build).unwrap();

        assert_eq!(
            excludes_as_strings(&report),
            vec!["app-core-be/src".to_string()],
            "only the part of that repo nothing asked for is dropped"
        );
        let kept: Vec<String> = report
            .kept
            .iter()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect();
        assert_eq!(
            kept,
            vec![
                ".dockerignore".to_string(),
                "app/main.rs".to_string(),
                "app-core-be/listeners.yml".to_string(),
            ]
        );
        let dirs: Vec<String> = report
            .kept_dirs
            .iter()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect();
        assert_eq!(
            dirs,
            vec!["app".to_string(), "app-core-be".to_string()],
            "a dropped directory ulak still puts on the server has to be \
             in the ledger, or it becomes the empty shell nobody can clear"
        );
    }

    #[test]
    fn an_exclude_still_outranks_the_build_context() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(root, "app/main.rs");
        touch(root, "app/secrets.key");
        fs::write(root.join(".dockerignore"), "*\n!app\n").unwrap();

        let build = BuildFilter::new(&[context(root)], &[]);
        let report = plan_in(root, root, &cfg(&["*.key"], &[], &[]), &build).unwrap();
        assert!(
            excludes_as_strings(&report).contains(&"app/secrets.key".to_string()),
            "the exclude still wins: {:?}",
            excludes_as_strings(&report)
        );
    }

    #[test]
    fn an_include_reaches_into_a_directory_the_dockerignore_drops() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(root, "app/main.rs");
        touch(root, "assets/keep/logo.png");
        touch(root, "assets/junk.bin");
        fs::write(root.join(".dockerignore"), "*\n!app\n").unwrap();
        let build = BuildFilter::new(&[context(root)], &[]);

        let report = plan_in(root, root, &cfg(&[], &[], &[]), &build).unwrap();
        assert_eq!(excludes_as_strings(&report), vec!["assets".to_string()]);

        let include = cfg(&[], &["assets/keep/logo.png"], &[]);
        let report = plan_in(root, root, &include, &build).unwrap();
        assert_eq!(
            excludes_as_strings(&report),
            vec!["assets/junk.bin".to_string()]
        );
        assert_eq!(
            kept_as_strings(&report),
            vec![".dockerignore", "app/main.rs", "assets/keep/logo.png"]
        );

        touch(root, "assets/keep/deep/icon.svg");
        let whole = cfg(&[], &["assets/keep/"], &[]);
        let report = plan_in(root, root, &whole, &build).unwrap();
        assert_eq!(
            kept_as_strings(&report),
            vec![
                ".dockerignore",
                "app/main.rs",
                "assets/keep/deep/icon.svg",
                "assets/keep/logo.png"
            ]
        );
        let rescan = plan_in(root, &root.join("assets/keep/deep"), &whole, &build).unwrap();
        assert_eq!(kept_as_strings(&rescan), vec!["assets/keep/deep/icon.svg"]);

        fs::write(root.join(".dockerignore"), "*\n!app\n!assets\n**/deep\n").unwrap();
        let build = BuildFilter::new(&[context(root)], &[]);
        let kept = kept_as_strings(&plan_in(root, root, &whole, &build).unwrap());
        assert!(
            kept.contains(&"assets/keep/deep/icon.svg".to_string()),
            "{kept:?}"
        );
        assert!(!is_ignored(root, &root.join("assets/keep/deep"), &whole, &build).unwrap());
    }

    #[test]
    fn a_build_context_reads_its_dockerignore_and_never_the_gitignore() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(root, "app/main.rs");
        touch(root, "app/dist/bundle.js");
        touch(root, "junk/big.bin");
        fs::write(root.join(".gitignore"), "dist/\napp/\n").unwrap();
        fs::write(root.join(".dockerignore"), "*\n!app\n").unwrap();

        let build = BuildFilter::new(&[context(root)], &[]);
        let report = plan_in(root, root, &cfg(&[], &[], &[]), &build).unwrap();
        assert_eq!(
            excludes_as_strings(&report),
            vec![".gitignore".to_string(), "junk".to_string()],
            "the `.dockerignore` drops the `.gitignore` like any other top-level file"
        );
        assert_eq!(
            kept_as_strings(&report),
            vec![".dockerignore", "app/dist/bundle.js", "app/main.rs"]
        );
    }

    #[test]
    fn filter_pattern_escapes_wildcards() {
        assert_eq!(rsync_filter_pattern("data"), "/data");
        assert_eq!(rsync_filter_pattern("cache[old]"), "/cache\\[old]");
        assert_eq!(rsync_filter_pattern("rel*eases"), "/rel\\*eases");
    }

    #[test]
    fn newline_names_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        touch(root, "ok.txt");
        fs::write(root.join("bad\nname.txt"), b"x").unwrap();

        let report = plan(root, &cfg(&[], &[], &[]));
        assert_eq!(report.bad_names.len(), 1);
        assert!(report.bad_names[0].contains("\\n"));
    }

    #[test]
    fn wildcard_names_get_escaped_patterns() {
        assert_eq!(rsync_exclude_pattern(b"plain/path.txt"), b"/plain/path.txt");
        assert_eq!(
            rsync_exclude_pattern(b"we[ird*name?"),
            b"/we\\[ird\\*name\\?".to_vec()
        );
        assert_eq!(
            rsync_exclude_pattern(b"back\\slash"),
            b"/back\\slash".to_vec()
        );
    }

    #[test]
    fn a_rule_names_the_same_files_whatever_the_anchor() {
        let tmp = tempfile::tempdir().unwrap();
        let w = tmp.path();
        let repo = w.join("repo");
        for rel in [
            "repo/data/db",
            "repo/secret.txt",
            "repo/src/main.rs",
            "web/uploads/a.png",
            "web/index.html",
        ] {
            touch(w, rel);
        }
        let written = cfg(&["/secret.txt"], &[], &["data/", "../web/uploads/"]);
        let none = BuildFilter::default();

        let narrow = plan_in(&repo, &repo, &rebase(&written, &repo, &repo), &none).unwrap();
        assert_eq!(kept_as_strings(&narrow), ["src/main.rs"]);
        assert_eq!(excludes_as_strings(&narrow), ["secret.txt"]);

        let wide = rebase(&written, &repo, w);
        let (mut kept, mut excluded) = (Vec::new(), Vec::new());
        for scope in [repo.clone(), w.join("web")] {
            let part = plan_in(w, &scope, &wide, &none).unwrap();
            kept.extend(kept_as_strings(&part));
            excluded.extend(excludes_as_strings(&part));
        }
        kept.sort();
        assert_eq!(kept, ["repo/src/main.rs", "web/index.html"]);
        assert_eq!(excluded, ["repo/secret.txt"]);
    }

    #[test]
    fn rules_are_written_from_the_project_and_read_from_the_anchor() {
        let repo = Path::new("/w/repo");
        let w = Path::new("/w");
        let protect =
            |anchor: &Path, entries: &[&str]| rebase(&cfg(&[], &[], entries), repo, anchor).protect;
        let exclude =
            |anchor: &Path, lines: &[&str]| rebase(&cfg(lines, &[], &[]), repo, anchor).exclude;

        assert_eq!(
            protect(
                w,
                &["data/", "./data", "/data", "../web/uploads", "data/../logs"]
            ),
            [
                "repo/data",
                "repo/data",
                "repo/data",
                "web/uploads",
                "repo/logs"
            ]
        );
        assert!(
            protect(w, &[".", "..", "../..", "../../elsewhere"]).is_empty(),
            "the project itself, a folder above it and one outside the anchor name nothing that travels"
        );
        assert_eq!(
            protect(repo, &["data/", "../repo/data", "../web/uploads"]),
            ["data", "data"]
        );

        assert_eq!(
            exclude(
                w,
                &[
                    "node_modules",
                    "*.log",
                    "**/upload/",
                    "/**/tmp",
                    "# note",
                    "/secret.txt",
                    "web/dist/",
                    "!/keep.txt",
                    "./a/b",
                    "../web/dist/",
                ]
            ),
            [
                "node_modules",
                "*.log",
                "**/upload/",
                "/**/tmp",
                "# note",
                "/repo/secret.txt",
                "/repo/web/dist/",
                "!/repo/keep.txt",
                "/repo/a/b",
                "/web/dist/",
                "!/repo/",
            ]
        );
        assert_eq!(
            exclude(
                repo,
                &[
                    "/secret.txt",
                    "../repo/x",
                    "../web/dist",
                    "../*/x",
                    "../re[a-p]o/y",
                    "../w*/z",
                    "../**/cache/",
                    "!../**/keep",
                    "../**/",
                ]
            ),
            ["/secret.txt", "/x", "/x", "/y", "/**/cache/", "!/**/keep"]
        );
        let docker = Path::new("/w/repo/docker");
        assert_eq!(protect(docker, &["docker/pgdata/", "data/"]), ["pgdata"]);
        assert_eq!(as_written(repo, docker, "pgdata"), "docker/pgdata");
        assert_eq!(
            exclude(docker, &["/docker/cache/", "node_modules", "/secret.txt"]),
            ["/cache/", "node_modules"]
        );
        assert_eq!(
            exclude(docker, &["*/cache/", "**/tmp", "/*/**/logs"]),
            ["/cache/", "**/tmp", "/**/logs"]
        );
        let elsewhere = Path::new("/elsewhere/repo");
        let written = cfg(&["/secret.txt"], &["a/b"], &["data/"]);
        assert_eq!(rebase(&written, elsewhere, w), written);
        assert_eq!(as_written(elsewhere, w, "repo/data"), "repo/data");
    }

    #[test]
    fn a_project_folder_is_never_judged_by_its_own_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let w = tmp.path();
        let api = w.join("api");
        touch(w, "api/main.rs");
        touch(w, "api/api/nested.rs");
        let written = cfg(&["api"], &[], &[]);
        let none = BuildFilter::default();

        let narrow = plan_in(&api, &api, &rebase(&written, &api, &api), &none).unwrap();
        assert_eq!(kept_as_strings(&narrow), vec!["main.rs"]);
        assert_eq!(excludes_as_strings(&narrow), vec!["api".to_string()]);

        let wide_rules = rebase(&written, &api, w);
        let wide = plan_in(w, &api, &wide_rules, &none).unwrap();
        assert_eq!(kept_as_strings(&wide), vec!["api/main.rs"]);
        assert_eq!(excludes_as_strings(&wide), vec!["api/api".to_string()]);
        assert!(!is_ignored(w, &api, &wide_rules, &none).unwrap());
        assert!(is_ignored(w, &api.join("api"), &wide_rules, &none).unwrap());
    }

    #[test]
    fn a_folder_named_like_a_glob_is_respelled_literally() {
        let tmp = tempfile::tempdir().unwrap();
        let w = tmp.path();
        let repo = w.join("app[1]");
        for rel in [
            "app[1]/main.rs",
            "app[1]/secret.txt",
            "app[1]/secrets/prod.env",
            "app[1]/secrets/junk.tmp",
        ] {
            touch(w, rel);
        }
        let written = cfg(&["/secret.txt", "/secrets/"], &["/secrets/prod.env"], &[]);
        let report = plan_in(
            w,
            &repo,
            &rebase(&written, &repo, w),
            &BuildFilter::default(),
        )
        .unwrap();
        assert_eq!(
            kept_as_strings(&report),
            ["app[1]/main.rs", "app[1]/secrets/prod.env"]
        );
        assert_eq!(
            excludes_as_strings(&report),
            ["app[1]/secret.txt", "app[1]/secrets/junk.tmp"]
        );
    }

    #[test]
    fn what_doctor_suggests_reads_back_as_the_path_it_meant() {
        let repo = Path::new("/w/repo");
        let w = Path::new("/w");
        assert_eq!(as_written(repo, w, "repo/data"), "data");
        assert_eq!(as_written(repo, w, "web/uploads"), "../web/uploads");
        assert_eq!(as_written(Path::new("/w/a/b"), w, "c/d"), "../../c/d");
        for rel in ["repo/data", "web/uploads", "repo/a/b"] {
            let written = as_written(repo, w, rel);
            assert_eq!(rebase(&cfg(&[], &[], &[&written]), repo, w).protect, [rel]);
        }
    }
}
