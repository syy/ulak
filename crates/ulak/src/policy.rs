//! `buildx policy eval` and `policy test`: what a build policy reads on
//! this machine, carried to the server that evaluates it.
//!
//! Both commands need the builder — `eval` to resolve a source's
//! metadata, `test` for the platform and any metadata its cases ask for —
//! so they run where the builder is, against a copy of the files they
//! read. Which files those are was read from Buildx 0.37.2's source
//! (`commands/policy/{eval,test}.go`, `policy/tester.go`) and the parts a
//! client can show without a daemon were measured against that client:
//!
//! * **The working directory is the policy's filesystem.** Both open `.`
//!   as an `os.Root`/`os.DirFS`, and a policy reaches through it twice: an
//!   `import data.lib.x` loads `lib/x.rego` from it, and the
//!   `load_json` builtin reads any file in it. So the whole working
//!   directory travels, as ONE directory entry and not as a build
//!   context: Buildx's root ignores `.dockerignore`, and a file narrowed
//!   away would leave the server's stale copy to answer an import — a
//!   PASS for a policy that no longer exists here.
//! * **`policy test <path> [--filename NAME]`** reads `NAME.rego` and
//!   the `*_test.rego` files at `<path>`, all through that root. Measured:
//!   an absolute path or one climbing out with `..` fails with "invalid
//!   argument" before anything is read. Its argv therefore travels
//!   untouched and fails on the server the same way it fails here —
//!   respelling it would make Ulak pass where Docker refuses.
//! * **`policy eval -f NAME SOURCE`** reads `NAME.rego` with a plain
//!   `os.ReadFile`, so `NAME` may sit anywhere; `-f -` reads stdin and
//!   `--print` reads no policy at all. `--filename` is the deprecated
//!   spelling of the same variable, and the last one typed wins. The
//!   file travels beside the working directory and `NAME` is respelled
//!   relative to it — from anywhere in the workspace, and not from
//!   outside it: the anchor is widened for good (`workspace_anchor`), so
//!   one policy kept in `~/org` would re-lay the whole remote workspace
//!   one level up, which `build` declines for `--secret` too.
//! * **The source** is remote only with the four prefixes `parseSource`
//!   checks — `docker-image://`, `git://`, `http://`, `https://`.
//!   Everything else is a local path that Buildx `os.Stat`s and then
//!   names `local://context` whatever it was, so its contents never
//!   matter — measured, `eval /nonexistent/ctx` answers "invalid local
//!   path" before dialling a builder. One inside the working directory
//!   is already on the server; one outside it is refused by name rather
//!   than synced whole just to be stat'd.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Result;

use crate::buildflags::{self, Grammar, Words};
use crate::catalog::Resolved;
use crate::config::Workspace;
use crate::docker::{Remote, Tty, relative_from, remote_workdir, status_code, stdin_when};
use crate::footprint::{Entry, Footprint, Why};
use crate::lockfile::WorkspaceLock;
use crate::sync;
use crate::ui::{self, fail};

/// `docker buildx policy eval --help`, Buildx 0.37.2, plus the hidden
/// `--filename` its source still registers.
const EVAL: Grammar = Grammar {
    values: &[
        ("--builder", None),
        ("--fields", None),
        ("--file", Some('f')),
        ("--filename", None),
        ("--platform", None),
    ],
    switches: &[
        ("--debug", Some('D')),
        ("--help", Some('h')),
        ("--print", None),
    ],
};

/// `docker buildx policy test --help`, Buildx 0.37.2.
const TEST: Grammar = Grammar {
    values: &[("--builder", None), ("--filename", None), ("--run", None)],
    switches: &[("--debug", Some('D')), ("--help", Some('h'))],
};

/// The prefixes `parseSource` treats as not-a-path. Nothing else is:
/// `git@host:repo` and `ftp://x` are stat'd as local paths.
const REMOTE_SOURCES: &[&str] = &["docker-image://", "git://", "http://", "https://"];

/// What one policy command needs carried, and the argv it runs with.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// The argv for the server, respelled where a path had to be.
    pub args: Vec<String>,
    /// `eval`'s policy file, when it is read from disk.
    pub policy_file: Option<PathBuf>,
    /// `eval -f -`: the policy arrives on stdin, which must travel.
    pub reads_stdin: bool,
}

pub fn run(resolved: &Resolved) -> Result<ExitCode> {
    let workspace = Workspace::locate()?;
    let remote = Remote::to(&workspace.ssh_dest()?)?;
    let leaf = resolved.entry.path.last().copied().unwrap_or_default();
    let grammar = if leaf == "eval" { &EVAL } else { &TEST };
    let words = buildflags::read(&resolved.argv, resolved.tail_start, grammar);
    // Docker's own usage: nothing is read, so nothing needs carrying.
    if words.on(&resolved.argv, "--help") {
        return status_code(remote.docker_with_stdin(
            &resolved.argv,
            None,
            Tty::Auto,
            &[],
            stdin_when(false),
        )?);
    }

    let plan = if leaf == "eval" {
        plan_eval(&workspace.root, &workspace.cwd, &resolved.argv, &words)?
    } else {
        Plan {
            args: resolved.argv.clone(),
            policy_file: None,
            reads_stdin: false,
        }
    };

    let cwd = workspace.cwd.clone();
    let anchor = crate::invocation::workspace_anchor(
        workspace.workspace_id(),
        crate::invocation::common_ancestor(&[workspace.root.as_path(), cwd.as_path()]),
    );
    let footprint = footprint(&anchor, &cwd, plan.policy_file.as_deref());
    let project = workspace.into_project(anchor);
    let ssh = remote.ssh.clone();

    let _lock = WorkspaceLock::acquire(project.workspace_id())?;
    let report = sync::run_sync(
        &project,
        &footprint,
        &ssh,
        &sync::SyncOptions {
            dry_run: false,
            max_delete_override: None,
            quiet: true,
            over_budget: sync::OverBudget::Ask,
        },
        &crate::proc::Budget::new(crate::proc::RECONCILE),
    )?;
    if report.pushed + report.deleted > 0 {
        ui::dim(&format!(
            "workspace synced ({} pushed, {} deleted)",
            report.pushed, report.deleted
        ));
    }
    // Neither command writes a file, so nothing comes home.
    let workdir = remote_workdir(&project)?;
    status_code(remote.docker_with_stdin(
        &plan.args,
        Some(&workdir),
        Tty::Auto,
        &[],
        stdin_when(plan.reads_stdin),
    )?)
}

/// The working directory whole, plus `eval`'s policy file wherever in the
/// workspace it is.
fn footprint(anchor: &Path, cwd: &Path, policy_file: Option<&Path>) -> Footprint {
    let entry = |local: &Path, is_dir: bool| Entry {
        local: local.to_path_buf(),
        is_dir,
        exists: true,
        empty: is_dir && std::fs::read_dir(local).is_ok_and(|mut d| d.next().is_none()),
        why: Why::Build,
        service: "docker buildx policy".into(),
        writable: false,
    };
    let mut entries = vec![entry(cwd, true)];
    let mut pinned = Vec::new();
    if let Some(file) = policy_file {
        entries.push(entry(file, false));
        pinned.push(file.to_path_buf());
    }
    Footprint {
        anchor: anchor.to_path_buf(),
        entries,
        server_refs: Vec::new(),
        whole_anchor: cwd == anchor,
        // Deliberately none: a context would bring its `.dockerignore`
        // with it, and the policy's root does not obey one.
        contexts: Vec::new(),
        pinned,
        model_json: String::new(),
    }
}

/// `policy eval`'s source and policy file, checked here and respelled.
pub fn plan_eval(root: &Path, cwd: &Path, argv: &[String], words: &Words) -> Result<Plan> {
    let mut args = argv.to_vec();
    // Respelled right to left, so a rewrite never moves a span still to
    // be rewritten in the same word.
    let mut edits: Vec<(usize, std::ops::Range<usize>, String)> = Vec::new();

    // Anything but one source is Buildx's own "accepts 1 arg(s)", and
    // it says so before reading a thing.
    if let [index] = words.positionals.as_slice() {
        let raw = argv[*index].as_str();
        if !REMOTE_SOURCES.iter().any(|p| raw.starts_with(p)) {
            let here = absolute(cwd, raw);
            if !here.exists() {
                return Err(fail!("policy eval source {raw} is not here")
                    .now("Buildx reads a source without a docker-image://, git:// or http(s):// prefix as a path on this machine")
                    .now("name the image as docker-image://NAME, or point at a directory that exists")
                    .into_err());
            }
            let real = here.canonicalize().unwrap_or(here);
            if !real.starts_with(cwd) {
                return Err(fail!(
                    "policy eval source {raw} is outside the directory you are running in"
                )
                .now("Ulak carries the working directory, which is the policy's own filesystem, and nothing above it")
                .now("run it from a directory that holds the source — Buildx only checks that it exists")
                .into_err());
            }
            edits.push((*index, 0..raw.len(), relative_from(cwd, &real)));
        }
    }

    // With no flag Buildx reads its default, `Dockerfile.rego`, from the
    // working directory, which travels anyway.
    let mut policy_file = None;
    let mut reads_stdin = false;
    if !words.on(argv, "--print")
        && let Some(flag) = words.last(&["--file", "--filename"])
    {
        let Some((index, span)) = flag.value.clone() else {
            return Err(fail!("{} needs a policy name", flag.typed)
                .now("for example: ulak docker buildx policy eval -f Dockerfile .")
                .into_err());
        };
        let raw = &argv[index][span.clone()];
        // `-` is stdin, which travels; empty is Buildx's own refusal.
        reads_stdin = raw == "-";
        if !raw.is_empty() && raw != "-" {
            let name = real_dir(&buildflags::folded(&absolute(cwd, raw)));
            let mut file = name.clone().into_os_string();
            file.push(".rego");
            let file = PathBuf::from(file);
            if !file.is_file() {
                return Err(fail!(
                    "{} {raw} reads {}, which is not here",
                    flag.typed,
                    file.display()
                )
                .now("Buildx appends .rego to the name: -f Dockerfile reads Dockerfile.rego")
                .into_err());
            }
            let real_file = file.canonicalize().unwrap_or_else(|_| file.clone());
            if !file.starts_with(root) || !real_file.starts_with(root) {
                return Err(fail!(
                    "{} {raw} reads {}, outside this workspace {}",
                    flag.typed,
                    real_file.display(),
                    root.display()
                )
                .now("Ulak carries files under the workspace only; moving its root for one policy would re-lay the whole server copy")
                .now(format!(
                    "copy the policy into the workspace, or pipe it: {} - < {} (Buildx then names the policy `stdin`)",
                    flag.typed,
                    file.display()
                ))
                .into_err());
            }
            edits.push((index, span, relative_from(cwd, &name)));
            policy_file = Some(file);
        }
    }

    edits.sort_by_key(|e| std::cmp::Reverse((e.0, e.1.start)));
    for (index, span, with) in edits {
        args[index].replace_range(span, &with);
    }
    Ok(Plan {
        args,
        policy_file,
        reads_stdin,
    })
}

/// `path` with its directory canonicalized and its last name kept, so a
/// policy reached through a symlinked directory (`/tmp` is one on macOS)
/// anchors where its real directory is — while the name, which only
/// gains `.rego` later, is never resolved on its own.
fn real_dir(path: &Path) -> PathBuf {
    match (path.parent().map(Path::canonicalize), path.file_name()) {
        (Some(Ok(dir)), Some(base)) => dir.join(base),
        _ => path.to_path_buf(),
    }
}

fn absolute(cwd: &Path, raw: &str) -> PathBuf {
    match Path::new(raw) {
        p if p.is_absolute() => p.to_path_buf(),
        p => cwd.join(p),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    /// `repo/` holding a policy, a test directory and a context, with
    /// `cwd` at `repo/app` — the shape that makes `..` mean something.
    fn repo() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        for dir in ["app/ctx", "app/policies", "shared"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in [
            "app/Dockerfile.rego",
            "app/policies/web.rego",
            "shared/base.rego",
        ] {
            std::fs::write(root.join(file), "package docker\n").unwrap();
        }
        (temp, root)
    }

    fn eval(cwd: &Path, args: &[&str]) -> Result<Plan> {
        let argv = v(args);
        let words = buildflags::read(&argv, 3, &EVAL);
        let root = cwd.parent().unwrap();
        plan_eval(root, cwd, &argv, &words)
    }

    #[test]
    fn a_policy_file_anywhere_travels_and_is_respelled_without_its_suffix() {
        let (_t, root) = repo();
        let cwd = root.join("app");
        for (args, name) in [
            (
                vec!["buildx", "policy", "eval", "-f", "policies/web", "ctx"],
                "policies/web",
            ),
            (
                vec!["buildx", "policy", "eval", "--file=../shared/base", "ctx"],
                "../shared/base",
            ),
            (
                vec!["buildx", "policy", "eval", "-Df", "../shared/base", "ctx"],
                "../shared/base",
            ),
            (
                vec!["buildx", "policy", "eval", "-f=policies/web", "ctx"],
                "policies/web",
            ),
        ] {
            let plan = eval(&cwd, &args).unwrap();
            let file = cwd.join(format!("{name}.rego"));
            assert_eq!(
                plan.policy_file,
                Some(buildflags::folded(&file)),
                "{args:?}"
            );
            assert!(
                plan.args.iter().any(|a| a.ends_with(name)),
                "{:?}",
                plan.args
            );
        }
        // An absolute name is respelled relative, so it means the same
        // file under the server's workspace.
        let abs = format!("{}/shared/base", root.display());
        let plan = eval(&cwd, &["buildx", "policy", "eval", "-f", &abs, "ctx"]).unwrap();
        assert_eq!(plan.args[4], "../shared/base");
        assert_eq!(plan.args[5], "ctx");
    }

    #[test]
    fn a_policy_reached_through_a_symlinked_directory_anchors_at_its_real_one() {
        let (_t, root) = repo();
        let cwd = root.join("app");
        std::os::unix::fs::symlink(root.join("shared"), cwd.join("link")).unwrap();
        let plan = eval(
            &cwd,
            &["buildx", "policy", "eval", "-f", "link/base", "ctx"],
        )
        .unwrap();
        assert_eq!(plan.policy_file, Some(root.join("shared/base.rego")));
        assert_eq!(plan.args[4], "../shared/base");
    }

    #[test]
    fn a_policy_file_outside_the_workspace_is_refused_rather_than_moving_its_root() {
        let (_t, root) = repo();
        let cwd = root.join("app");
        for args in [
            vec!["buildx", "policy", "eval", "-f", "../shared/base", "ctx"],
            vec!["builder", "policy", "eval", "--file=../shared/base", "ctx"],
        ] {
            let argv = v(&args);
            let words = buildflags::read(&argv, 3, &EVAL);
            let err = plan_eval(&cwd, &cwd, &argv, &words).unwrap_err();
            let text = ui::flatten(&err);
            assert!(text.contains("outside this workspace"), "{text}");
            assert!(text.contains(" - < "), "{text}");
        }
    }

    #[test]
    fn stdin_travels_only_when_the_policy_is_read_from_it() {
        let (_t, root) = repo();
        let cwd = root.join("app");
        assert!(
            eval(&cwd, &["buildx", "policy", "eval", "-f", "-", "ctx"])
                .unwrap()
                .reads_stdin
        );
        assert!(
            !eval(
                &cwd,
                &["buildx", "policy", "eval", "-f", "Dockerfile", "ctx"]
            )
            .unwrap()
            .reads_stdin
        );
        assert!(
            !eval(
                &cwd,
                &["buildx", "policy", "eval", "--print", "-f", "-", "ctx"]
            )
            .unwrap()
            .reads_stdin
        );
    }

    #[test]
    fn the_last_file_flag_wins_across_both_spellings() {
        let (_t, root) = repo();
        let cwd = root.join("app");
        let plan = eval(
            &cwd,
            &[
                "buildx",
                "policy",
                "eval",
                "-f",
                "nope",
                "--filename",
                "policies/web",
                "ctx",
            ],
        )
        .unwrap();
        assert_eq!(plan.policy_file, Some(cwd.join("policies/web.rego")));
    }

    #[test]
    fn stdin_print_and_the_default_name_read_no_file_of_their_own() {
        let (_t, root) = repo();
        let cwd = root.join("app");
        for args in [
            vec!["buildx", "policy", "eval", "-f", "-", "ctx"],
            vec![
                "buildx", "policy", "eval", "--print", "-f", "missing", "ctx",
            ],
            vec!["buildx", "policy", "eval", "ctx"],
        ] {
            let plan = eval(&cwd, &args).unwrap();
            assert_eq!(plan.policy_file, None, "{args:?}");
            assert_eq!(plan.args, v(&args), "{args:?}");
        }
        // `--print=false` turns it back off, so the file is read again.
        let err = eval(
            &cwd,
            &[
                "buildx",
                "policy",
                "eval",
                "--print=false",
                "-f",
                "missing",
                "ctx",
            ],
        )
        .unwrap_err();
        assert!(
            ui::flatten(&err).contains("missing.rego"),
            "{}",
            ui::flatten(&err)
        );
    }

    #[test]
    fn a_policy_file_that_is_not_here_is_refused_by_the_flag_typed() {
        let (_t, root) = repo();
        let cwd = root.join("app");
        for (args, quoted) in [
            (
                vec!["buildx", "policy", "eval", "--file", "gone", "ctx"],
                "--file gone reads",
            ),
            (
                vec!["buildx", "policy", "eval", "--file=gone", "ctx"],
                "--file gone reads",
            ),
            (
                vec!["builder", "policy", "eval", "-fgone", "ctx"],
                "-f gone reads",
            ),
            (
                vec!["builder", "policy", "eval", "--filename=gone", "ctx"],
                "--filename gone reads",
            ),
        ] {
            let text = ui::flatten(&eval(&cwd, &args).unwrap_err());
            assert!(text.contains(quoted), "{args:?}: {text}");
            assert!(text.contains("gone.rego"), "{text}");
        }
    }

    #[test]
    fn only_four_prefixes_make_a_source_remote() {
        let (_t, root) = repo();
        let cwd = root.join("app");
        for source in [
            "docker-image://alpine",
            "git://github.com/docker/buildx",
            "https://github.com/docker/buildx.git",
            "http://example.com/ctx.tar",
        ] {
            let plan = eval(&cwd, &["buildx", "policy", "eval", source]).unwrap();
            assert_eq!(plan.args[3], source);
        }
        // `git@…` is not one of them: Buildx stats it as a path.
        let err = eval(&cwd, &["buildx", "policy", "eval", "git@github.com:x/y"]).unwrap_err();
        assert!(
            ui::flatten(&err).contains("is not here"),
            "{}",
            ui::flatten(&err)
        );
    }

    #[test]
    fn a_local_source_must_be_here_and_under_the_working_directory() {
        let (_t, root) = repo();
        let cwd = root.join("app");
        let plan = eval(&cwd, &["buildx", "policy", "eval", "ctx"]).unwrap();
        assert_eq!(plan.args[3], "ctx");
        let abs = format!("{}/app/ctx", root.display());
        let plan = eval(&cwd, &["buildx", "policy", "eval", &abs]).unwrap();
        assert_eq!(plan.args[3], "ctx", "an absolute source is respelled");

        let err = eval(&cwd, &["buildx", "policy", "eval", "../shared"]).unwrap_err();
        assert!(
            ui::flatten(&err).contains("outside"),
            "{}",
            ui::flatten(&err)
        );
        let err = eval(&cwd, &["buildx", "policy", "eval", "nothing"]).unwrap_err();
        assert!(
            ui::flatten(&err).contains("is not here"),
            "{}",
            ui::flatten(&err)
        );
    }

    #[test]
    fn a_flag_value_is_never_read_as_the_source() {
        // To `build`'s grammar `--fields` and `--platform` are unknown,
        // so their values would have looked like two more sources.
        let (_t, root) = repo();
        let cwd = root.join("app");
        let plan = eval(
            &cwd,
            &[
                "buildx",
                "policy",
                "eval",
                "--fields",
                "image",
                "--platform",
                "linux/amd64",
                "ctx",
            ],
        )
        .unwrap();
        assert_eq!(
            plan.args[3..],
            v(&["--fields", "image", "--platform", "linux/amd64", "ctx"])
        );
        let argv = v(&[
            "buildx",
            "policy",
            "test",
            "--run",
            "allow",
            "--filename",
            "Dockerfile",
            "tests",
        ]);
        let words = buildflags::read(&argv, 3, &TEST);
        assert_eq!(words.positionals, vec![7]);
    }

    #[test]
    fn the_working_directory_travels_whole_and_ignores_dockerignore() {
        let (_t, root) = repo();
        let cwd = root.join("app");
        let file = root.join("shared/base.rego");
        let fp = footprint(&root, &cwd, Some(&file));
        assert!(
            fp.contexts.is_empty(),
            "a context would bring .dockerignore along"
        );
        assert!(!fp.whole_anchor);
        assert_eq!(
            fp.entries
                .iter()
                .map(|e| (e.local.clone(), e.is_dir))
                .collect::<Vec<_>>(),
            vec![(cwd.clone(), true), (file.clone(), false)]
        );
        assert_eq!(fp.pinned, vec![file]);
        assert!(footprint(&cwd, &cwd, None).whole_anchor);
    }

    #[test]
    fn a_symlinked_policy_file_pointing_outside_the_workspace_is_refused() {
        let (_t, root) = repo();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.rego");
        std::fs::write(&secret, "package docker\n").unwrap();
        let link = root.join("app/escape.rego");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        let err = eval(
            &root.join("app"),
            &["buildx", "policy", "eval", "-f", "escape", "."],
        )
        .unwrap_err();
        let msg = crate::ui::flatten(&err);
        assert!(msg.contains("outside this workspace"), "{msg}");
        assert!(msg.contains("-f - <"), "{msg}");
    }
}
