//! Deletion authority: the paths ulak itself put in a workspace, per destination.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::config::WorkspaceStateKey;

fn ledger_path(key: &WorkspaceStateKey) -> Option<PathBuf> {
    Some(crate::intent::workspace_state_dir_path(key)?.join("ledger"))
}

const MAGIC: &[u8] = b"#ulak-ledger 2";
// Any other version is refused, never read as v1: `>row` lines would then stop
// excluding the real path, and the pull would plant a deleted file back.
const VERSION_PREFIX: &[u8] = b"#ulak-ledger ";
// A relative path may begin with `@`, so every line carries a kind prefix.
const ANCHOR: u8 = b'@';
const ROW: u8 = b'>';

#[derive(Default)]
struct Ledger {
    by_anchor: BTreeMap<Vec<u8>, BTreeSet<Vec<u8>>>,
    unanchored: BTreeSet<Vec<u8>>,
}

impl Ledger {
    fn rows_under(&self, anchor: &Path) -> impl Iterator<Item = &Vec<u8>> {
        self.by_anchor
            .get(anchor_key(anchor).as_slice())
            .into_iter()
            .flatten()
            .chain(&self.unanchored)
    }

    fn all_rows(&self) -> impl Iterator<Item = &Vec<u8>> {
        self.by_anchor.values().flatten().chain(&self.unanchored)
    }
}

fn anchor_key(anchor: &Path) -> Vec<u8> {
    anchor.as_os_str().as_encoded_bytes().to_vec()
}

fn read(key: &WorkspaceStateKey) -> Ledger {
    let Some(path) = ledger_path(key) else {
        return Ledger::default();
    };
    let Ok(bytes) = std::fs::read(&path) else {
        // A missing ledger claims nothing, so nothing is deletable: stale, never lost.
        return Ledger::default();
    };
    if version_of(&bytes) == Version::Unknown {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            crate::ui::warn(
                "this workspace's ledger was written by a newer Ulak and was not read — nothing already on the server can be retired by this version",
            );
            crate::ui::dim(&format!(
                "upgrade Ulak, or let this version claim the workspace again: rm {}",
                path.display()
            ));
        });
        return Ledger::default();
    }
    parse(&bytes)
}

#[derive(Debug, PartialEq)]
enum Version {
    Flat,
    Anchored,
    Unknown,
}

fn version_of(bytes: &[u8]) -> Version {
    let first = bytes.split(|b| *b == b'\n').next().unwrap_or_default();
    if first == MAGIC {
        Version::Anchored
    } else if first.starts_with(VERSION_PREFIX) {
        Version::Unknown
    } else {
        Version::Flat
    }
}

fn parse(bytes: &[u8]) -> Ledger {
    let mut out = Ledger::default();
    match version_of(bytes) {
        Version::Anchored => {}
        Version::Unknown => return out,
        Version::Flat => {
            out.unanchored = bytes
                .split(|b| *b == b'\n')
                .filter(|l| !l.is_empty())
                .map(<[u8]>::to_vec)
                .collect();
            return out;
        }
    }
    let mut lines = bytes.split(|b| *b == b'\n');
    lines.next();
    let mut anchor: Option<Vec<u8>> = None;
    let mut rows: BTreeSet<Vec<u8>> = BTreeSet::new();
    for line in lines {
        match line.split_first() {
            Some((&ANCHOR, rest)) => {
                if let Some(previous) = anchor.take() {
                    out.by_anchor.entry(previous).or_default().append(&mut rows);
                }
                anchor = Some(unescape(rest));
            }
            Some((&ROW, rest)) if !rest.is_empty() => {
                rows.insert(rest.to_vec());
            }
            _ => {}
        }
    }
    if let Some(last) = anchor {
        out.by_anchor.entry(last).or_default().append(&mut rows);
    }
    out
}

fn render(ledger: &Ledger) -> Vec<u8> {
    let mut out = Vec::with_capacity(MAGIC.len() + 1);
    out.extend_from_slice(MAGIC);
    out.push(b'\n');
    for (anchor, rows) in &ledger.by_anchor {
        if rows.is_empty() {
            continue;
        }
        out.push(ANCHOR);
        out.extend_from_slice(&escape(anchor));
        out.push(b'\n');
        for row in rows {
            out.push(ROW);
            out.extend_from_slice(row);
            out.push(b'\n');
        }
    }
    out
}

// Rows are newline-free; an anchor is a user directory and may hold a newline.
fn escape(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    for b in raw {
        match b {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\n' => out.extend_from_slice(b"\\n"),
            _ => out.push(*b),
        }
    }
    out
}

fn unescape(line: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(line.len());
    let mut bytes = line.iter();
    while let Some(b) = bytes.next() {
        if *b != b'\\' {
            out.push(*b);
            continue;
        }
        match bytes.next() {
            Some(b'n') => out.push(b'\n'),
            Some(b'\\') => out.push(b'\\'),
            Some(other) => {
                out.push(b'\\');
                out.push(*other);
            }
            None => out.push(b'\\'),
        }
    }
    out
}

/// Merges: a writer claims what it sent and retires only paths the server really lost,
/// from every anchor's rows; it never speaks for paths outside its footprint.
pub fn store(
    key: &WorkspaceStateKey,
    anchor: &Path,
    claimed: &[Vec<u8>],
    retired: &[String],
    retired_dirs: &[String],
) {
    let Some(path) = ledger_path(key) else {
        return;
    };
    let mut ledger = read(key);
    // v1 rows are unanchored; the manifest allows one anchor at a time, so this writer
    // adopts them. Left unanchored, no writer could ever retire them.
    let adopted = std::mem::take(&mut ledger.unanchored);
    let mine = ledger.by_anchor.entry(anchor_key(anchor)).or_default();
    mine.extend(adopted);
    mine.extend(claimed.iter().cloned());

    let gone: BTreeSet<Vec<u8>> = retired
        .iter()
        .map(|p| p.clone().into_bytes())
        .chain(retired_dirs.iter().map(|d| dir_row(d.as_bytes())))
        .collect();
    if !gone.is_empty() {
        for rows in ledger.by_anchor.values_mut() {
            rows.retain(|row| !gone.contains(row));
        }
    }

    if let Some(dir) = path.parent() {
        let _ = crate::invocation::private_dir(dir);
    }
    let _ = write_atomic(&path, &render(&ledger));
}

/// Rename, never truncate: `passthrough::run` reads this as rsync's exclude list
/// without the workspace lock, and a short read lets a deleted file be recreated.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp.{}", std::process::id()));
    let tmp = path.with_file_name(name);
    crate::invocation::write_private(&tmp, bytes)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

pub fn forget(key: &WorkspaceStateKey) {
    if let Some(path) = ledger_path(key) {
        let _ = std::fs::remove_file(path);
    }
}

/// Only rows under `anchor` that are gone from disk, not merely excluded:
/// excluding is not deleting.
pub fn doomed(key: &WorkspaceStateKey, anchor: &Path, kept_now: &[Vec<u8>]) -> Vec<String> {
    let previous = read(key);
    let current: BTreeSet<&Vec<u8>> = kept_now.iter().collect();
    let mut listing_cache: BTreeMap<PathBuf, BTreeSet<std::ffi::OsString>> = BTreeMap::new();
    previous
        .rows_under(anchor)
        .filter(|rel| !rel.ends_with(b"/"))
        .filter(|rel| !current.contains(*rel))
        .filter_map(|rel| String::from_utf8(rel.clone()).ok())
        .filter(|rel| !still_on_disk(anchor, rel, &mut listing_cache))
        .collect()
}

pub fn doomed_dirs(key: &WorkspaceStateKey, anchor: &Path) -> Vec<String> {
    let previous = read(key);
    let mut listing_cache: BTreeMap<PathBuf, BTreeSet<std::ffi::OsString>> = BTreeMap::new();
    let mut gone: Vec<String> = previous
        .rows_under(anchor)
        .filter_map(|rel| {
            let rel = rel.strip_suffix(b"/")?;
            String::from_utf8(rel.to_vec()).ok()
        })
        .filter(|rel| !still_on_disk(anchor, rel, &mut listing_cache))
        .collect();
    gone.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    gone
}

/// Directory rows are left out: excluding a directory would stop rsync descending
/// into it and strand the container's output inside on the server.
pub fn synced_files(key: &WorkspaceStateKey) -> Vec<Vec<u8>> {
    read(key)
        .all_rows()
        .filter(|rel| !rel.ends_with(b"/"))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub fn dir_row(rel: &[u8]) -> Vec<u8> {
    let mut row = rel.to_vec();
    row.push(b'/');
    row
}

// Not `Path::exists`: case-insensitive macOS would keep a renamed file's old
// spelling alive on the case-sensitive server.
fn still_on_disk(
    anchor: &Path,
    rel: &str,
    cache: &mut BTreeMap<PathBuf, BTreeSet<std::ffi::OsString>>,
) -> bool {
    let full = anchor.join(rel);
    let (Some(parent), Some(name)) = (full.parent(), full.file_name()) else {
        return false;
    };
    let names = cache.entry(parent.to_path_buf()).or_insert_with(|| {
        std::fs::read_dir(parent)
            .map(|entries| entries.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default()
    });
    names.contains(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: &str) -> WorkspaceStateKey {
        crate::config::WorkspaceKey::from_namespace("ledger-tests", Path::new(id))
            .unwrap()
            .state_key("test-server")
    }

    fn ledger_path(id: &str) -> Option<PathBuf> {
        super::ledger_path(&key(id))
    }

    fn read(id: &str) -> Ledger {
        super::read(&key(id))
    }

    fn store(
        id: &str,
        anchor: &Path,
        claimed: &[Vec<u8>],
        retired: &[String],
        retired_dirs: &[String],
    ) {
        super::store(&key(id), anchor, claimed, retired, retired_dirs);
    }

    fn forget(id: &str) {
        super::forget(&key(id));
    }

    fn doomed(id: &str, anchor: &Path, kept_now: &[Vec<u8>]) -> Vec<String> {
        super::doomed(&key(id), anchor, kept_now)
    }

    fn doomed_dirs(id: &str, anchor: &Path) -> Vec<String> {
        super::doomed_dirs(&key(id), anchor)
    }

    fn synced_files(id: &str) -> Vec<Vec<u8>> {
        super::synced_files(&key(id))
    }

    fn bytes(paths: &[&str]) -> Vec<Vec<u8>> {
        paths.iter().map(|p| p.as_bytes().to_vec()).collect()
    }

    fn claim(id: &str, anchor: &Path, paths: &[&str]) {
        store(id, anchor, &bytes(paths), &[], &[]);
    }

    fn rows(id: &str) -> BTreeSet<Vec<u8>> {
        read(id).all_rows().cloned().collect()
    }

    #[test]
    fn one_destination_cannot_retire_another_destinations_claim() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path();
        let workspace = crate::config::WorkspaceKey::from_namespace(
            "ledger-destinations",
            Path::new("/same/checkout/compose.yaml"),
        )
        .unwrap();
        let a = workspace.state_key("server-a");
        let b = workspace.state_key("server-b");
        std::fs::write(anchor.join("old.txt"), b"old").unwrap();
        let claimed = bytes(&["old.txt"]);
        super::store(&a, anchor, &claimed, &[], &[]);
        super::store(&b, anchor, &claimed, &[], &[]);

        std::fs::remove_file(anchor.join("old.txt")).unwrap();
        assert_eq!(super::doomed(&a, anchor, &[]), vec!["old.txt"]);
        assert_eq!(super::doomed(&b, anchor, &[]), vec!["old.txt"]);

        super::store(&a, anchor, &[], &["old.txt".to_string()], &[]);
        assert!(super::doomed(&a, anchor, &[]).is_empty());
        assert_eq!(
            super::doomed(&b, anchor, &[]),
            vec!["old.txt"],
            "server A's receipt must leave server B's ownership row intact"
        );

        super::forget(&a);
        super::forget(&b);
    }

    #[test]
    fn only_what_we_put_there_can_be_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path();
        let id = format!("ledger-test-{}", std::process::id());

        std::fs::write(anchor.join("keep.rs"), b"x").unwrap();
        std::fs::write(anchor.join("gone.rs"), b"x").unwrap();
        claim(&id, anchor, &["keep.rs", "gone.rs"]);

        std::fs::remove_file(anchor.join("gone.rs")).unwrap();
        let now = bytes(&["keep.rs", "migrations/001.sql"]);

        assert_eq!(
            doomed(&id, anchor, &now),
            vec!["gone.rs"],
            "only the file we synced and the user removed"
        );
        forget(&id);
    }

    #[test]
    fn a_newly_excluded_file_is_not_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path();
        let id = format!("ledger-excl-{}", std::process::id());
        std::fs::write(anchor.join("build.log"), b"x").unwrap();
        claim(&id, anchor, &["build.log"]);

        assert!(doomed(&id, anchor, &[]).is_empty());
        forget(&id);
    }

    #[test]
    fn a_stored_ledger_is_replaced_whole_and_never_truncated_in_place() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path();
        let id = format!("ledger-atomic-{}", std::process::id());

        claim(&id, anchor, &["a.txt"]);
        let path = ledger_path(&id).expect("a state dir to write into");
        let first = std::fs::metadata(&path).unwrap().ino();

        claim(&id, anchor, &["b.txt"]);
        let second = std::fs::metadata(&path).unwrap().ino();
        assert_ne!(
            first, second,
            "the second store must land as a fresh file renamed over the old one, \
             not as a truncation a concurrent pull could read halfway"
        );

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "the temp file carries the mode, not the rename"
        );

        let leftovers: Vec<String> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(&id) && n.contains(".tmp."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "a successful store leaves no scratch behind: {leftovers:?}"
        );

        forget(&id);
    }

    #[test]
    fn a_case_only_rename_retires_the_old_spelling() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path();
        let id = format!("ledger-case-{}", std::process::id());
        std::fs::write(anchor.join("Foo.txt"), b"x").unwrap();
        claim(&id, anchor, &["Foo.txt"]);

        std::fs::rename(anchor.join("Foo.txt"), anchor.join("foo.txt")).unwrap();
        assert_eq!(
            doomed(&id, anchor, &bytes(&["foo.txt"])),
            vec!["Foo.txt"],
            "the old spelling must be retired on the server"
        );
        forget(&id);
    }

    #[test]
    fn a_directory_ulak_put_there_can_also_be_retired() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path();
        let id = format!("ledger-dirs-{}", std::process::id());

        std::fs::create_dir_all(anchor.join("site/stays")).unwrap();
        std::fs::create_dir_all(anchor.join("site/goes/deeper")).unwrap();
        std::fs::write(anchor.join("site/goes/deeper/x.txt"), b"x").unwrap();
        claim(
            &id,
            anchor,
            &[
                "site/",
                "site/goes/",
                "site/goes/deeper/",
                "site/goes/deeper/x.txt",
                "site/stays/",
            ],
        );

        std::fs::remove_dir_all(anchor.join("site/goes")).unwrap();
        assert_eq!(
            doomed_dirs(&id, anchor),
            vec!["site/goes/deeper", "site/goes"],
            "deepest first, so a removed subtree comes apart from the leaves up"
        );
        assert_eq!(
            doomed(&id, anchor, &[]),
            vec!["site/goes/deeper/x.txt"],
            "only files may reach the rm"
        );
        forget(&id);
    }

    #[test]
    fn the_pull_is_handed_files_to_refuse_and_never_a_directory() {
        let id = format!("ledger-synced-{}", std::process::id());
        claim(
            &id,
            Path::new("/repo"),
            &["site/", "site/index.html", "site/deep/", "site/deep/a.txt"],
        );
        assert_eq!(
            synced_files(&id),
            bytes(&["site/deep/a.txt", "site/index.html"]),
            "directory rows must not reach the pull's exclude list"
        );
        forget(&id);
    }

    #[test]
    fn a_newly_excluded_directory_is_not_deleted_either() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path();
        let id = format!("ledger-excl-dir-{}", std::process::id());
        std::fs::create_dir_all(anchor.join("build")).unwrap();
        claim(&id, anchor, &["build/"]);

        assert!(doomed_dirs(&id, anchor).is_empty());
        forget(&id);
    }

    #[test]
    fn without_a_ledger_nothing_is_deletable() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(doomed("ledger-absent-xyz", tmp.path(), &[]).is_empty());
    }

    #[test]
    fn roundtrip_survives_odd_but_legal_names() {
        let id = format!("ledger-rt-{}", std::process::id());
        let paths = bytes(&["a b/c.txt", "üni̇code/file.rs", "we[ird]*.txt", "@sign.txt"]);
        store(&id, Path::new("/repo"), &paths, &[], &[]);
        assert_eq!(rows(&id), paths.iter().cloned().collect());
        forget(&id);
        assert!(rows(&id).is_empty());
    }

    #[test]
    fn a_narrow_run_cannot_unclaim_what_a_build_put_there() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path();
        let id = format!("ledger-merge-{}", std::process::id());
        std::fs::create_dir_all(anchor.join("src")).unwrap();
        std::fs::create_dir_all(anchor.join("app")).unwrap();
        std::fs::write(anchor.join("src/main.rs"), b"x").unwrap();
        std::fs::write(anchor.join("app/index.js"), b"x").unwrap();

        claim(
            &id,
            anchor,
            &["app/", "app/index.js", "src/", "src/main.rs"],
        );
        claim(&id, anchor, &["app/", "app/index.js"]);

        assert!(
            synced_files(&id).contains(&b"src/main.rs".to_vec()),
            "the pull's creating pass excludes exactly this list; a row missing \
             from it is a file --ignore-existing may plant back in the repo"
        );

        std::fs::remove_file(anchor.join("src/main.rs")).unwrap();
        assert_eq!(
            doomed(&id, anchor, &bytes(&["app/index.js"])),
            vec!["src/main.rs"],
            "un-claimed is undeletable: nothing would ever retire this file again"
        );
        forget(&id);
    }

    #[test]
    fn a_row_leaves_only_when_the_server_actually_lost_it() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path();
        let id = format!("ledger-retire-{}", std::process::id());
        std::fs::create_dir_all(anchor.join("site")).unwrap();
        claim(&id, anchor, &["site/", "site/a.txt", "site/b.txt"]);

        store(
            &id,
            anchor,
            &[],
            &["site/a.txt".to_string()],
            &[/* site/ survived */],
        );
        assert_eq!(
            rows(&id),
            bytes(&["site/", "site/b.txt"]).into_iter().collect(),
            "the removed file goes, the directory that refused to go stays claimed"
        );

        std::fs::remove_dir(anchor.join("site")).unwrap();
        assert_eq!(doomed_dirs(&id, anchor), vec!["site"]);
        forget(&id);
    }

    #[test]
    fn a_row_is_only_retired_by_a_writer_that_shares_its_anchor() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path();
        let inner = outer.join("repo");
        std::fs::create_dir_all(inner.join("src")).unwrap();
        std::fs::write(inner.join("src/main.rs"), b"x").unwrap();
        let id = format!("ledger-anchor-{}", std::process::id());

        claim(&id, outer, &["repo/src/main.rs"]);
        assert!(
            doomed(&id, &inner, &[]).is_empty(),
            "a row measured from another anchor names a file this writer never saw"
        );
        assert_eq!(synced_files(&id), bytes(&["repo/src/main.rs"]));

        std::fs::remove_file(inner.join("src/main.rs")).unwrap();
        assert_eq!(doomed(&id, outer, &[]), vec!["repo/src/main.rs"]);
        forget(&id);
    }

    #[test]
    fn rows_from_a_ledger_without_anchors_are_adopted_not_orphaned() {
        let tmp = tempfile::tempdir().unwrap();
        let anchor = tmp.path();
        let id = format!("ledger-v1-{}", std::process::id());
        let path = ledger_path(&id).unwrap();
        crate::invocation::private_dir(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"keep.rs\ngone.rs\nsite/\n").unwrap();
        std::fs::write(anchor.join("keep.rs"), b"x").unwrap();

        assert_eq!(
            doomed(&id, anchor, &bytes(&["keep.rs"])),
            vec!["gone.rs"],
            "an upgrade must not make every file already up there undeletable"
        );
        assert_eq!(doomed_dirs(&id, anchor), vec!["site"]);

        store(
            &id,
            anchor,
            &bytes(&["keep.rs"]),
            &["gone.rs".to_string()],
            &[],
        );
        assert_eq!(
            rows(&id),
            bytes(&["keep.rs", "site/"]).into_iter().collect(),
            "and the rows come back filed under the anchor that claimed them"
        );
        forget(&id);
    }

    #[test]
    fn a_ledger_from_a_newer_ulak_is_refused_rather_than_read_as_v1() {
        let id = format!("ledger-v3-{}", std::process::id());
        let path = ledger_path(&id).unwrap();
        crate::invocation::private_dir(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"#ulak-ledger 3\n@/repo\n>site/index.html\n").unwrap();

        assert!(
            synced_files(&id).is_empty(),
            "a row read out of a format we cannot parse is worse than no row: {:?}",
            synced_files(&id)
        );
        let tmp = tempfile::tempdir().unwrap();
        assert!(
            doomed(&id, tmp.path(), &[]).is_empty() && doomed_dirs(&id, tmp.path()).is_empty(),
            "nothing may be deleted on the strength of a file we did not understand"
        );

        std::fs::write(&path, b"#ulak-ledger 2\r\n@/repo\r\n>site/index.html\r\n").unwrap();
        assert!(synced_files(&id).is_empty(), "{:?}", synced_files(&id));

        forget(&id);
    }

    #[test]
    fn the_bytes_a_ledger_is_written_in_do_not_move_by_accident() {
        let mut ledger = Ledger::default();
        ledger.by_anchor.insert(
            anchor_key(Path::new("/repo")),
            bytes(&["site/", "site/index.html"]).into_iter().collect(),
        );
        assert_eq!(
            render(&ledger),
            b"#ulak-ledger 2\n@/repo\n>site/\n>site/index.html\n".to_vec(),
        );
        assert_eq!(version_of(&render(&ledger)), Version::Anchored);
    }

    #[test]
    fn an_anchor_with_a_newline_in_it_cannot_forge_a_row() {
        let anchor = PathBuf::from("/od\nd\\path");
        let mut ledger = Ledger::default();
        ledger
            .by_anchor
            .insert(anchor_key(&anchor), bytes(&["a.txt"]).into_iter().collect());
        let back = parse(&render(&ledger));
        assert_eq!(
            back.rows_under(&anchor).cloned().collect::<Vec<_>>(),
            bytes(&["a.txt"])
        );
        assert!(back.unanchored.is_empty());
        assert_eq!(back.by_anchor.len(), 1);
    }
}
