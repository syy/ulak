use crate::ssh::sh_quote;

// Paths travel as single-quoted positional parameters: no heredoc a filename could end.
// `linked` keeps rows under a symlinked parent, which `rm -f` and `rmdir -p` would follow.
pub(crate) fn removal_script(
    remote_dir: &str,
    doomed: &[String],
    doomed_dirs: &[String],
) -> String {
    // Reject `..` only as a path component: `v1..v2.patch` is a legal name.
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

fn set_args(paths: &[String]) -> String {
    let mut out = String::from("set --");
    for p in paths {
        out.push_str(" \\\n");
        out.push_str(&quoted_row(p));
    }
    out.push('\n');
    out
}

// Quoted whole: `sh_quote` leaves a leading `~/` unquoted, which would aim `rm` at home.
fn quoted_row(path: &str) -> String {
    format!("'{}'", path.replace('\'', "'\\''"))
}

pub(crate) struct Removal {
    pub(crate) count: usize,
    pub(crate) files: Vec<String>,
    pub(crate) dirs: Vec<String>,
    // Directories are not counted: a `rmdir` the container's work refused is not pending.
    pub(crate) kept_files: usize,
}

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
            // No receipt is no confirmation: every doomed file still counts as kept.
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

    #[test]
    fn no_filename_can_end_the_removal_payload_or_become_a_command() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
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
        assert_eq!(removal.kept_files, 1);

        let removal = parse_removal("DELETED 4\n", &doomed, &doomed_dirs);
        assert_eq!(removal.files, doomed);
        assert_eq!(removal.dirs, doomed_dirs);
        assert_eq!(removal.kept_files, 0);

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
