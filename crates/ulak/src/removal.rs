//! The server-side removal round: the script and the receipt it returns.
//!
//! sync.rs decides WHAT is doomed (the ledger, the judgements and the
//! budget) and runs the round (`sync::delete_remote`); this module owns
//! the shell script no filename can escape and reading its answer back.
//! The answer is what the ledger retires, so a truncated one confirms
//! nothing: without the trailing `DELETED` receipt every doomed row stays
//! claimed.

use crate::ssh::sh_quote;

/// The removal round as a script no FILENAME can escape.
///
/// The two lists used to travel as the bodies of quoted heredocs, and a
/// file named exactly `ULAK_DOOMED` — a legal name walk.rs syncs without
/// a murmur, and one that sorts ahead of most rows — ended the heredoc
/// early. Every remaining doomed path was then read by the remote shell
/// as a COMMAND, with the workspace as its cwd: the deletions after it
/// silently did not happen (they retry forever, and nothing says so),
/// and a row spelling `scripts/deploy.sh` ran. There is no terminator to
/// hit now — the paths arrive as single-quoted positional parameters,
/// which the shell reads as data whatever they say.
///
/// The `case` guard stays for what quoting does not answer: a row that
/// names something OUTSIDE the workspace. It rejects only a `..` PATH
/// COMPONENT, never the substring — `v1..v2.patch` and `2024..2025.csv`
/// are legal names, and a substring test left them doomed on every sync
/// forever while the summary claimed the workspace was clean.
///
/// `linked` keeps a row when any directory on its way is now a symlink,
/// checked right before its `rm -f` or `rmdir -p`: both resolve every
/// component, so a row under a parent the server replaced with a symlink
/// reached through it, and `rmdir -p` removed an empty directory from
/// wherever it pointed. The judgement already leaves such rows alone
/// (`spare_dirs_above`); this holds even when the server changes the path
/// after the judgement, or a directory row outlives the file row that
/// revealed the symlink.
pub(crate) fn removal_script(
    remote_dir: &str,
    doomed: &[String],
    doomed_dirs: &[String],
) -> String {
    // "" and /* keep the rm inside the workspace; the four `..` shapes
    // are the traversal, spelled as components so a name that merely
    // CONTAINS two dots is not caught with them.
    const OUTSIDE: &str = "\"\"|/*|..|../*|*/../*|*/..";
    let mut script = format!("cd {} || exit 1\nn=0\n", sh_quote(remote_dir));
    // Every proper prefix of $1, deepest first; the row's own last
    // component is left out, since `rm -f` removes a symlink leaf itself.
    script.push_str(
        "linked() {\n\
         q=$1\n\
         while :; do\n\
         case $q in */*) q=${q%/*} ;; *) return 1 ;; esac\n\
         [ -L \"$q\" ] && return 0\n\
         done\n\
         }\n",
    );
    script.push_str(&set_args(doomed));
    script.push_str(&format!(
        "for p in \"$@\"; do\n\
         case \"$p\" in {OUTSIDE}) printf 'ULAK_KEPT_FILE %s\\n' \"$p\"; continue ;; esac\n\
         if linked \"$p\"; then printf 'ULAK_KEPT_FILE %s\\n' \"$p\"; continue; fi\n\
         if rm -f -- \"$p\"; then n=$((n+1)); else printf 'ULAK_KEPT_FILE %s\\n' \"$p\"; fi\n\
         d=${{p%/*}}\n\
         [ \"$d\" != \"$p\" ] && rmdir -p -- \"$d\" 2>/dev/null\n\
         done\n"
    ));
    script.push_str(&set_args(doomed_dirs));
    // A directory the file loop's `rmdir -p` already took is GONE, not
    // kept — so "still a directory" is the test, never the exit code.
    script.push_str(&format!(
        "for p in \"$@\"; do\n\
         case \"$p\" in {OUTSIDE}) printf 'ULAK_KEPT_DIR %s\\n' \"$p\"; continue ;; esac\n\
         if linked \"$p\"; then printf 'ULAK_KEPT_DIR %s\\n' \"$p\"; continue; fi\n\
         if rmdir -p -- \"$p\" 2>/dev/null; then n=$((n+1))\n\
         elif [ -d \"$p\" ]; then printf 'ULAK_KEPT_DIR %s\\n' \"$p\"\n\
         fi\n\
         done\n"
    ));
    script.push_str("printf 'DELETED %s\\n' \"$n\"\n");
    script
}

/// One list, as the shell's positional parameters — one path per line so
/// a workspace retiring ten thousand rows does not arrive as a single
/// megabyte-long line.
fn set_args(paths: &[String]) -> String {
    let mut out = String::from("set --");
    for p in paths {
        out.push_str(" \\\n");
        out.push_str(&quoted_row(p));
    }
    out.push('\n');
    out
}

/// A doomed row as one shell word, with no exceptions.
///
/// `ssh::sh_quote` deliberately leaves a leading `~/` UNQUOTED, because
/// `-v ~/data:/app` is how a user names the server's home and the tilde
/// has to survive to the far shell. A doomed row is a path inside the
/// workspace and must never expand to anything else: a directory really
/// may be named `~`, and that hole would aim the `rm` at the remote home
/// directory instead. Quoted whole, it cannot.
fn quoted_row(path: &str) -> String {
    format!("'{}'", path.replace('\'', "'\\''"))
}

/// What a removal round actually achieved.
pub(crate) struct Removal {
    /// Files and directories together, for the summary line.
    pub(crate) count: usize,
    /// The doomed FILES the server really lost.
    pub(crate) files: Vec<String>,
    /// The doomed DIRECTORIES the server really lost.
    pub(crate) dirs: Vec<String>,
    /// Doomed FILES the server still holds: listed for deletion, not
    /// applied. `status` and `doctor` read this number, so reporting it
    /// as zero is the workspace quietly drifting while both say it is
    /// clean. Directories are deliberately not counted — a `rmdir` the
    /// container's own work refused is the right answer, not a deletion
    /// anyone is waiting for.
    pub(crate) kept_files: usize,
}

/// Read the script's answer: the count, and — by subtraction from what it
/// says it KEPT — the paths that really went. Every ledger row is
/// newline-free (walk.rs), so a marker plus the path is one unambiguous
/// line.
///
/// The trailing `DELETED` line is the receipt, and without it nothing is
/// un-claimed. Subtracting from a truncated answer would read silence as
/// "all of them went" and hand the workspace a set of files with nobody
/// claiming them — the failure the sync engine is here to prevent, in
/// the one place that has real licence to remove a row.
pub(crate) fn parse_removal(stdout: &str, doomed: &[String], doomed_dirs: &[String]) -> Removal {
    let mut finished = None;
    let mut kept_files: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    let mut kept_dirs: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("ULAK_KEPT_FILE ") {
            kept_files.insert(rest);
        } else if let Some(rest) = line.strip_prefix("ULAK_KEPT_DIR ") {
            kept_dirs.insert(rest);
        } else if let Some(rest) = line.strip_prefix("DELETED ") {
            finished = Some(rest.trim().parse().unwrap_or(0));
        }
    }
    let Some(count) = finished else {
        return Removal {
            count: 0,
            files: Vec::new(),
            dirs: Vec::new(),
            // No receipt is no confirmation, so every doomed file is
            // still up there as far as anyone here knows.
            kept_files: doomed.len(),
        };
    };
    let files: Vec<String> = doomed
        .iter()
        .filter(|p| !kept_files.contains(p.as_str()))
        .cloned()
        .collect();
    Removal {
        count,
        kept_files: doomed.len() - files.len(),
        files,
        dirs: doomed_dirs
            .iter()
            .filter(|d| !kept_dirs.contains(d.as_str()))
            .cloned()
            .collect(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::process::Command;

    /// Run a removal round the way the server runs it: `sh -s` with the
    /// script on stdin (ssh.rs:script_attempt), in a real directory.
    ///
    /// The script is the only part of a deletion that a filename gets to
    /// influence, so it is tested against a shell rather than by reading
    /// the text back — a claim about what `sh` does with a name is worth
    /// exactly as much as the shell's answer to it.
    pub(crate) fn run_removal(
        dir: &std::path::Path,
        home: &std::path::Path,
        doomed: &[&str],
        doomed_dirs: &[&str],
    ) -> String {
        let own = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let script = removal_script(&dir.to_string_lossy(), &own(doomed), &own(doomed_dirs));
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-s").env("HOME", home);
        let out = crate::proc::run_bounded(&mut cmd, Some(script.into_bytes()), crate::proc::PROBE)
            .expect("a shell to run the removal script");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn touch(path: &std::path::Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, b"x").unwrap();
    }

    /// A filename is data, and the payload has to carry it as data.
    ///
    /// The doomed lists used to travel as the bodies of quoted heredocs.
    /// A file named exactly `ULAK_DOOMED` — legal, synced without a
    /// murmur by walk.rs, and sorted ahead of most rows by the BTreeSet
    /// the list comes from — ended the heredoc on its own line. Every
    /// remaining doomed path was then read by the far shell as a COMMAND
    /// with the workspace as its cwd: the deletions after it silently
    /// did not happen, and a row spelling a script ran instead.
    #[test]
    fn no_filename_can_end_the_removal_payload_or_become_a_command() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // `touch pwned` is a legal filename. Read as a command it makes
        // a file called `pwned`, which is the whole proof: nothing in a
        // doomed list may ever be executed.
        for name in ["ULAK_DOOMED", "touch pwned", "after.txt"] {
            touch(&dir.join(name));
        }
        let out = run_removal(
            dir,
            dir,
            &["ULAK_DOOMED", "touch pwned", "after.txt"],
            &["ULAK_DOOMED_DIRS"],
        );

        assert!(
            !dir.join("pwned").exists(),
            "a doomed row was executed as a command: {out}"
        );
        for name in ["ULAK_DOOMED", "touch pwned", "after.txt"] {
            assert!(
                !dir.join(name).exists(),
                "{name} survived the removal round: {out}"
            );
        }
        assert!(out.contains("DELETED 3"), "wrong receipt: {out}");
        assert!(
            !out.contains("ULAK_KEPT"),
            "nothing here should have been kept: {out}"
        );
    }

    /// Two dots in a name are not a way out of the workspace.
    ///
    /// The guard was `*..*`, a substring test: `v1..v2.patch` and
    /// `2024..2025.csv` are legal names that sync fine, and deleting one
    /// locally left it doomed on every sync forever — reported as kept,
    /// counted as zero pending, so `status` and `doctor` both called the
    /// workspace clean while it held a file the project had removed.
    /// What the guard is actually for is a `..` PATH COMPONENT, and that
    /// still has to be refused whole.
    #[test]
    fn a_legal_name_with_two_dots_is_retired_and_a_real_traversal_is_not() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("workspace");
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        touch(&ws.join("v1..v2.patch"));
        touch(&ws.join("2024..2025.csv"));
        touch(&ws.join("sneak.txt"));
        touch(&tmp.path().join("outside.txt"));

        let out = run_removal(
            &ws,
            tmp.path(),
            &[
                "v1..v2.patch",
                "2024..2025.csv",
                "../outside.txt",
                "sub/../sneak.txt",
                "/etc/passwd",
                "..",
            ],
            &[],
        );

        assert!(
            !ws.join("v1..v2.patch").exists() && !ws.join("2024..2025.csv").exists(),
            "a legal name with two dots must be retirable: {out}"
        );
        assert!(
            tmp.path().join("outside.txt").exists() && ws.join("sneak.txt").exists(),
            "a `..` component must never reach the rm: {out}"
        );
        assert!(tmp.path().join("workspace").exists(), "`..` itself ran");
        for kept in [
            "ULAK_KEPT_FILE ../outside.txt",
            "ULAK_KEPT_FILE sub/../sneak.txt",
            "ULAK_KEPT_FILE /etc/passwd",
            "ULAK_KEPT_FILE ..",
        ] {
            assert!(out.contains(kept), "missing {kept} in: {out}");
        }
        assert!(out.contains("DELETED 2"), "wrong receipt: {out}");
    }

    /// A row that reads like a home path is still a path in the
    /// workspace.
    ///
    /// `ssh::sh_quote` leaves a leading `~/` unquoted on purpose, so
    /// `-v ~/data:/app` still names the server's home. A workspace may
    /// legally hold a directory called `~`, and quoting these rows that
    /// way would aim the `rm` at the remote home directory instead —
    /// where the `case` guard would refuse it, leaving the real file
    /// undeletable forever.
    #[test]
    fn a_row_that_looks_like_a_home_path_stays_inside_the_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("workspace");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        touch(&home.join("notes.txt"));
        touch(&ws.join("~/notes.txt"));

        let out = run_removal(&ws, &home, &["~/notes.txt"], &[]);
        assert!(
            home.join("notes.txt").exists(),
            "the removal escaped into $HOME: {out}"
        );
        assert!(
            !ws.join("~/notes.txt").exists(),
            "the workspace's own file was not retired: {out}"
        );
        assert!(out.contains("DELETED 1"), "wrong receipt: {out}");
    }

    /// The removal script keeps any row with a symlink on its way, checked
    /// right before its `rm -f` or `rmdir -p`, even for a row the judgement
    /// never saw restructured. Both commands resolve every component, and a
    /// directory row under a parent the server replaced with a symlink
    /// removed an empty directory from wherever the symlink pointed. A
    /// symlink LEAF is still removed itself, and a kept row stays claimed.
    #[test]
    fn the_removal_script_keeps_every_row_with_a_symlink_on_its_way() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("workspace");
        let volume = tmp.path().join("volume");
        touch(&volume.join("a.txt"));
        std::fs::create_dir_all(volume.join("cache")).unwrap();
        touch(&ws.join("real/b.txt"));
        std::fs::create_dir_all(ws.join("real/empty")).unwrap();
        std::os::unix::fs::symlink(&volume, ws.join("data")).unwrap();
        std::os::unix::fs::symlink(&volume, ws.join("real/link")).unwrap();
        std::os::unix::fs::symlink(&volume, ws.join("leaf")).unwrap();
        let files = ["data/a.txt", "leaf", "real/b.txt", "real/link/a.txt"];
        let dirs = ["data/cache", "real/empty", "real/link/cache"];

        let out = run_removal(&ws, tmp.path(), &files, &dirs);
        assert!(
            volume.join("a.txt").exists(),
            "a file went through a symlink: {out}"
        );
        assert!(
            volume.join("cache").is_dir(),
            "a directory went through a symlink: {out}"
        );
        assert!(
            std::fs::symlink_metadata(ws.join("leaf")).is_err(),
            "a symlink leaf is removed itself: {out}"
        );
        assert!(
            !ws.join("real/b.txt").exists() && !ws.join("real/empty").exists(),
            "{out}"
        );
        for kept in [
            "ULAK_KEPT_FILE data/a.txt",
            "ULAK_KEPT_FILE real/link/a.txt",
            "ULAK_KEPT_DIR data/cache",
            "ULAK_KEPT_DIR real/link/cache",
        ] {
            assert!(out.lines().any(|l| l == kept), "{kept} missing: {out}");
        }
        let own = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let removal = parse_removal(&out, &own(&files), &own(&dirs));
        assert_eq!(removal.files, ["leaf", "real/b.txt"]);
        assert_eq!(removal.dirs, ["real/empty"]);
        assert_eq!(removal.kept_files, 2);
    }

    /// What the ledger is allowed to forget after a removal round.
    ///
    /// `rmdir` refusing a directory the container has since filled is the
    /// right answer, not a failure — but the row has to survive it, or
    /// nothing may ever try again and the directory stands on the server
    /// for good. The count stays what the server counted: a directory the
    /// file loop's `rmdir -p` already took is gone without being counted
    /// twice.
    #[test]
    fn only_what_the_server_confirmed_losing_leaves_the_ledger() {
        let doomed = vec!["site/a.txt".to_string(), "site/b.txt".to_string()];
        let doomed_dirs = vec!["site/full".to_string(), "site/empty".to_string()];
        let out = "ULAK_KEPT_FILE site/b.txt\n\
                   ULAK_KEPT_DIR site/full\n\
                   DELETED 2\n";
        let removal = parse_removal(out, &doomed, &doomed_dirs);
        assert_eq!(removal.count, 2);
        assert_eq!(removal.files, vec!["site/a.txt"]);
        assert_eq!(removal.dirs, vec!["site/empty"]);
        // The kept FILE is a deletion this sync listed and did not
        // apply, and this number is the only way status and doctor hear
        // about it. The kept DIRECTORY is not: a `rmdir` the container's
        // work refused is the right answer, and counting it would nag
        // about a deletion no `--max-delete` can ever apply.
        assert_eq!(removal.kept_files, 1);

        // Nothing kept: everything doomed really went.
        let removal = parse_removal("DELETED 4\n", &doomed, &doomed_dirs);
        assert_eq!(removal.files, doomed);
        assert_eq!(removal.dirs, doomed_dirs);
        assert_eq!(removal.kept_files, 0);

        // The output was cut off before the receipt. Reading silence as
        // "all of them went" would leave those files on the server with
        // nobody claiming them — undeletable, and free to come home.
        let removal = parse_removal("ULAK_KEPT_FILE site/b.txt\n", &doomed, &doomed_dirs);
        assert_eq!(removal.count, 0);
        assert!(
            removal.files.is_empty() && removal.dirs.is_empty(),
            "no receipt is not a confirmation"
        );
        assert_eq!(
            removal.kept_files, 2,
            "no receipt means every doomed file is still up there"
        );
    }
}
