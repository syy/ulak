//! `docker stack deploy` and `docker stack config`: a Compose model read by the CLIENT.
//!
//! Relative paths in every `-c` file resolve against the FIRST file's directory.
//! `stack` reads no `.env`: interpolation comes from the process environment alone.
//! Build contexts travel although deploy never builds: compose shares this workspace,
//! and two footprints over it would take turns dooming each other's files.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};

use crate::catalog::Resolved;
use crate::config::Project;
use crate::docker::{Remote, Tty, status_code};
use crate::invocation::Invocation;
use crate::lockfile::WorkspaceLock;
use crate::ssh::Ssh;
use crate::sync;
use crate::ui::{self, fail};

/// Anything absent is assumed to take a value: the conservative direction.
const LONG_WITHOUT_VALUE: &[&str] = &[
    "detach",
    "help",
    "prune",
    "quiet",
    "skip-interpolation",
    "with-registry-auth",
];

const SHORT_WITH_VALUE: &str = "c";
const SHORT_WITHOUT_VALUE: &str = "dq";

pub fn run(resolved: &Resolved) -> Result<ExitCode> {
    let mut args = resolved.argv.clone();
    let spec = StackSpec::parse(&args, resolved.tail_start)?;

    if spec.files.is_empty() {
        let remote = Remote::open()?;
        return status_code(remote.docker_with_stdin(
            &args,
            None,
            Tty::Auto,
            resolved.entry.secret_flags,
            stdin_for(),
        )?);
    }

    let cwd = std::env::current_dir().context("cannot read current directory")?;
    // `rebuild_in`, not `capture_in`: a stack's `-c` must not re-aim later bare
    // `ulak docker compose up` commands at the stack file.
    let inv = Invocation::rebuild_in(&cwd, &spec.as_compose_argv(), std::env::vars().collect())?;
    let mut project = Project::locate_from(inv)?;
    crate::audit::set_context(project.workspace_id());
    warn_about_unread_env_files(&project.inv);

    let dest = project.ssh_dest()?;
    let ssh = Ssh::new(&dest)?;
    let mut footprint = crate::footprint::resolve_cached(&project, &ssh, &dest)?;
    footprint.settle_anchor(project.workspace_id());
    project.anchor = footprint.anchor.clone();
    spec.rewrite(&project, &mut args)?;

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

    let workdir = project.remote_dir();
    let remote = Remote::to(&dest)?;
    let status = remote.docker_with_stdin(
        &args,
        Some(&workdir),
        Tty::Auto,
        resolved.entry.secret_flags,
        stdin_for(),
    )?;

    status_code(status)
}

/// `-c -` is refused in `claim`, so no stack command reads a stream.
fn stdin_for() -> std::process::Stdio {
    if wants_this_terminals_stdin(std::io::stdin().is_terminal()) {
        std::process::Stdio::inherit()
    } else {
        std::process::Stdio::null()
    }
}

fn wants_this_terminals_stdin(stdin_is_a_terminal: bool) -> bool {
    stdin_is_a_terminal
}

fn warn_about_unread_env_files(inv: &Invocation) {
    for path in unread_env_files(inv) {
        ui::warn(&format!(
            "{} is not read when this stack's variables are substituted",
            path.display()
        ));
        for line in UNREAD_ENV_ADVICE {
            ui::dim(line);
        }
    }
}

const UNREAD_ENV_ADVICE: &[&str] = &[
    "`docker stack` substitutes from the environment alone — here, the ssh session's",
    "an unset variable becomes the empty string, so `image: app:${TAG}` deploys as `app:`",
    "export the values in the server's shell profile, or write them into the compose file",
];

fn unread_env_files(inv: &Invocation) -> Vec<PathBuf> {
    if !inv.compose_files.iter().any(|f| interpolates(f)) {
        return Vec::new();
    }
    let mut found: Vec<PathBuf> = Vec::new();
    for dir in [inv.cwd.as_path(), inv.project_dir.as_path()] {
        let candidate = dir.join(".env");
        if candidate.is_file() && !found.contains(&candidate) {
            found.push(candidate);
        }
    }
    found
}

/// `$$` is Compose's escape for a literal `$`, so it goes first.
fn interpolates(file: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(file) else {
        return false;
    };
    text.replace("$$", "")
        .as_bytes()
        .windows(2)
        .any(|w| w[0] == b'$' && (w[1] == b'{' || w[1] == b'_' || w[1].is_ascii_alphabetic()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Slot {
    index: usize,
    offset: usize,
}

impl Slot {
    fn get(self, args: &[String]) -> &str {
        &args[self.index][self.offset..]
    }

    fn set(self, args: &mut [String], value: &str) {
        args[self.index] = format!("{}{value}", &args[self.index][..self.offset]);
    }
}

#[derive(Debug, Default)]
struct StackSpec {
    files: Vec<(Slot, String)>,
}

impl StackSpec {
    fn parse(args: &[String], tail_start: usize) -> Result<StackSpec> {
        let mut spec = StackSpec::default();
        let mut i = tail_start;
        while i < args.len() {
            let arg = args[i].as_str();
            if arg == "--" {
                break;
            }
            if let Some(long) = arg.strip_prefix("--") {
                if long == "help" {
                    return Ok(StackSpec::default());
                }
                if let Some((name, _)) = long.split_once('=') {
                    if name == "compose-file" {
                        let offset = "--".len() + name.len() + "=".len();
                        spec.claim(Slot { index: i, offset }, args)?;
                    }
                    i += 1;
                    continue;
                }
                if LONG_WITHOUT_VALUE.contains(&long) || i + 1 == args.len() {
                    i += 1;
                    continue;
                }
                if long == "compose-file" {
                    spec.claim(
                        Slot {
                            index: i + 1,
                            offset: 0,
                        },
                        args,
                    )?;
                }
                i += 2;
                continue;
            }
            if arg.len() > 1
                && let Some(bundle) = arg.strip_prefix('-')
            {
                i += spec.claim_bundle(bundle, i, args)?;
                continue;
            }
            i += 1;
        }
        Ok(spec)
    }

    fn claim_bundle(&mut self, bundle: &str, index: usize, args: &[String]) -> Result<usize> {
        for (pos, c) in bundle.char_indices() {
            if !SHORT_WITH_VALUE.contains(c) {
                if !SHORT_WITHOUT_VALUE.contains(c) {
                    return Ok(1);
                }
                continue;
            }
            let rest = &bundle[pos + c.len_utf8()..];
            let (slot, consumed) = if rest.is_empty() {
                if index + 1 == args.len() {
                    return Ok(1);
                }
                (
                    Slot {
                        index: index + 1,
                        offset: 0,
                    },
                    2,
                )
            } else {
                // Docker drops one `=` between a bundled flag and its value.
                let eaten = usize::from(rest.starts_with('='));
                let offset = "-".len() + pos + c.len_utf8() + eaten;
                (Slot { index, offset }, 1)
            };
            if c == 'c' {
                self.claim(slot, args)?;
            }
            return Ok(consumed);
        }
        Ok(1)
    }

    fn claim(&mut self, slot: Slot, args: &[String]) -> Result<()> {
        let raw = slot.get(args);
        if raw == "-" {
            return Err(
                fail!("Ulak cannot read a stack's compose file from stdin (`-c -`)")
                    .now("write it to a file and pass that path instead")
                    .now("the model has to be resolved before the stack can be deployed, and a stream can only be read once")
                    .into_err(),
            );
        }
        self.files.push((slot, raw.to_string()));
        Ok(())
    }

    fn as_compose_argv(&self) -> Vec<String> {
        let mut argv = Vec::with_capacity(self.files.len() * 2);
        for (_, raw) in &self.files {
            argv.push("-f".to_string());
            argv.push(raw.clone());
        }
        argv
    }

    /// Positional pairing with `as_compose_argv`; lengths are checked so a mismatch
    /// cannot rewrite one `-c` to another's path.
    fn rewrite(&self, project: &Project, args: &mut [String]) -> Result<()> {
        let resolved = &project.inv.compose_files;
        if resolved.len() != self.files.len() {
            return Err(fail!(
                "ulak resolved {} compose file(s) for a stack that names {}",
                resolved.len(),
                self.files.len()
            )
            .now("report this: the -c list and the resolved model have come apart")
            .into_err());
        }
        for ((slot, _), local) in self.files.iter().zip(resolved) {
            slot.set(args, &project.remote_rel(local)?);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let yaml = "services:\n  web:\n    image: nginx\n";
        std::fs::write(root.join("sub/stack.yml"), yaml).unwrap();
        std::fs::write(root.join("second.yml"), yaml).unwrap();
        (temp, root)
    }

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| (*s).to_string()).collect()
    }

    fn parse(parts: &[&str]) -> StackSpec {
        StackSpec::parse(&argv(parts), 2).unwrap()
    }

    fn named(spec: &StackSpec) -> Vec<String> {
        spec.files.iter().map(|(_, raw)| raw.clone()).collect()
    }

    fn project_in(cwd: &Path, anchor: &Path, files: &[&str]) -> Project {
        let mut argv = Vec::new();
        for f in files {
            argv.push("-f".to_string());
            argv.push((*f).to_string());
        }
        let inv = Invocation::rebuild_in(cwd, &argv, BTreeMap::new()).unwrap();
        let workspace_key = crate::config::WorkspaceKey::from_namespace(
            "test-client",
            inv.workspace_identity_path(),
        )
        .unwrap();
        Project {
            config_home: anchor.to_path_buf(),
            anchor: anchor.to_path_buf(),
            name: "fixture".into(),
            identity: inv.compose_identity(),
            stack_pin: None,
            config: crate::config::Config::default(),
            workspace_key,
            inv,
        }
    }

    fn project_for(root: &Path, files: &[&str]) -> Project {
        project_in(root, root, files)
    }

    #[test]
    fn the_flag_table_never_puts_one_flag_on_both_sides() {
        for c in SHORT_WITH_VALUE.chars() {
            assert!(!SHORT_WITHOUT_VALUE.contains(c), "-{c} is on both");
        }
        for flag in LONG_WITHOUT_VALUE {
            assert!(
                !matches!(*flag, "compose-file" | "resolve-image"),
                "--{flag} takes a value"
            );
        }
    }

    #[test]
    fn an_unknown_flag_is_assumed_to_take_a_value() {
        let spec = parse(&[
            "stack",
            "deploy",
            "--brand-new-flag",
            "mystack",
            "-c",
            "sub/stack.yml",
        ]);

        assert_eq!(named(&spec), vec!["sub/stack.yml"]);
    }

    #[test]
    fn every_compose_file_spelling_is_found() {
        for parts in [
            vec!["stack", "deploy", "-c", "sub/stack.yml", "st"],
            vec!["stack", "deploy", "-c=sub/stack.yml", "st"],
            vec!["stack", "deploy", "--compose-file", "sub/stack.yml", "st"],
            vec!["stack", "deploy", "--compose-file=sub/stack.yml", "st"],
            vec!["stack", "deploy", "-qc", "sub/stack.yml", "st"],
            vec!["stack", "deploy", "-qc=sub/stack.yml", "st"],
        ] {
            let spec = parse(&parts);
            assert_eq!(named(&spec), vec!["sub/stack.yml"], "{parts:?}");
        }
    }

    #[test]
    fn a_flag_after_the_stack_name_is_still_read() {
        let spec = parse(&["stack", "deploy", "mystack", "-c", "sub/stack.yml"]);

        assert_eq!(named(&spec), vec!["sub/stack.yml"]);
    }

    #[test]
    fn the_stack_name_is_never_mistaken_for_a_compose_file() {
        let spec = parse(&["stack", "deploy", "--prune", "mystack"]);
        assert!(spec.files.is_empty(), "a stack name is not a file");

        // The boolean must stand in FRONT of something it must not swallow, or the
        // assertion is blind.
        let spec = parse(&["stack", "deploy", "--prune", "-c", "sub/stack.yml"]);

        assert_eq!(
            named(&spec),
            vec!["sub/stack.yml"],
            "a boolean flag consumes no word"
        );
    }

    #[test]
    fn resolve_image_takes_a_value_that_is_not_a_file() {
        let spec = parse(&[
            "stack",
            "deploy",
            "--resolve-image",
            "changed",
            "-c",
            "sub/stack.yml",
            "st",
        ]);

        assert_eq!(named(&spec), vec!["sub/stack.yml"]);
    }

    #[test]
    fn every_compose_file_is_kept_in_the_order_it_was_typed() {
        let spec = parse(&[
            "stack",
            "deploy",
            "-c",
            "sub/stack.yml",
            "-c",
            "second.yml",
            "st",
        ]);

        assert_eq!(named(&spec), vec!["sub/stack.yml", "second.yml"]);
    }

    #[test]
    fn a_compose_file_from_stdin_is_refused_in_the_stacks_own_words() {
        let err = StackSpec::parse(&argv(&["stack", "deploy", "-c", "-", "st"]), 2).unwrap_err();

        assert!(format!("{err}").contains("stdin"), "{err}");
        assert!(format!("{err}").contains("`-c -`"), "{err}");
    }

    #[test]
    fn a_stack_never_reads_a_piped_stdin() {
        assert!(
            !wants_this_terminals_stdin(false),
            "a piped stdin belongs to whatever reads next, not to ssh"
        );
        assert!(
            wants_this_terminals_stdin(true),
            "a terminal has nothing queued on it to lose"
        );
        assert!(
            StackSpec::parse(&argv(&["stack", "deploy", "-c", "-", "st"]), 2).is_err(),
            "and the one spelling that would have read a stream is refused, not carried"
        );
    }

    #[test]
    fn asking_for_help_reads_no_file() {
        let spec = parse(&["stack", "config", "--help", "-c", "sub/stack.yml"]);

        assert!(spec.files.is_empty());
    }

    #[test]
    fn a_stack_that_names_no_compose_file_claims_nothing() {
        let spec = parse(&["stack", "deploy", "mystack"]);

        assert!(spec.files.is_empty(), "docker has no default to guess at");
    }

    #[test]
    fn the_first_compose_file_decides_the_project_directory() {
        let (_temp, root) = fixture();
        let project = project_for(&root, &["sub/stack.yml", "second.yml"]);

        assert_eq!(project.inv.project_dir, root.join("sub"));
        assert_eq!(
            project.inv.compose_files,
            vec![root.join("sub/stack.yml"), root.join("second.yml")]
        );
    }

    #[test]
    fn the_compose_files_are_respelled_where_they_landed() {
        let (_temp, root) = fixture();
        let mut args = argv(&[
            "stack",
            "deploy",
            "-c",
            "stack.yml",
            "--compose-file=../second.yml",
            "st",
        ]);
        let spec = StackSpec::parse(&args, 2).unwrap();
        let project = project_in(&root.join("sub"), &root, &["stack.yml", "../second.yml"]);

        spec.rewrite(&project, &mut args).unwrap();

        assert_eq!(args[3], "sub/stack.yml");
        assert_eq!(args[4], "--compose-file=second.yml");
    }

    #[test]
    fn an_absolute_compose_file_is_respelled_against_the_workspace() {
        let (_temp, root) = fixture();
        let absolute = root.join("sub/stack.yml");
        let mut args = argv(&["stack", "deploy", "-c", absolute.to_str().unwrap(), "st"]);
        let spec = StackSpec::parse(&args, 2).unwrap();
        let project = project_for(&root, &[absolute.to_str().unwrap()]);

        spec.rewrite(&project, &mut args).unwrap();

        assert_eq!(args[3], "sub/stack.yml", "an absolute path cannot travel");
    }

    fn interpolating(dot_env: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(
            root.join("sub/stack.yml"),
            "services:\n  web:\n    image: app:${TAG}\n",
        )
        .unwrap();
        for dir in dot_env {
            std::fs::write(root.join(dir).join(".env"), "TAG=1.2.3\n").unwrap();
        }
        (temp, root)
    }

    fn invocation(cwd: &Path, files: &[&str]) -> Invocation {
        let mut args = Vec::new();
        for f in files {
            args.push("-f".to_string());
            args.push((*f).to_string());
        }
        Invocation::rebuild_in(cwd, &args, BTreeMap::new()).unwrap()
    }

    #[test]
    fn an_env_file_stack_will_not_read_is_named_instead_of_left_to_surprise() {
        let (_temp, root) = interpolating(&["sub"]);
        let inv = invocation(&root, &["sub/stack.yml"]);

        assert_eq!(unread_env_files(&inv), vec![root.join("sub/.env")]);
    }

    #[test]
    fn a_cwd_and_a_project_directory_that_are_one_place_are_warned_about_once() {
        let (_temp, root) = interpolating(&["sub"]);
        let inv = invocation(&root.join("sub"), &["stack.yml"]);

        assert_eq!(unread_env_files(&inv), vec![root.join("sub/.env")]);
    }

    #[test]
    fn a_stack_with_nothing_to_interpolate_is_left_alone() {
        let (_temp, root) = fixture();
        std::fs::write(root.join(".env"), "TAG=1.2.3\n").unwrap();
        std::fs::write(root.join("sub/.env"), "TAG=1.2.3\n").unwrap();
        let inv = invocation(&root, &["sub/stack.yml"]);

        assert!(
            unread_env_files(&inv).is_empty(),
            "`image: nginx` needs no environment"
        );

        std::fs::write(
            root.join("sub/stack.yml"),
            "services:\n  web:\n    command: echo $${NOT_A_VAR}\n",
        )
        .unwrap();
        assert!(unread_env_files(&invocation(&root, &["sub/stack.yml"])).is_empty());
    }

    #[test]
    fn a_stack_with_no_env_file_anywhere_is_left_alone() {
        let (_temp, root) = interpolating(&[]);
        let inv = invocation(&root, &["sub/stack.yml"]);

        assert!(
            unread_env_files(&inv).is_empty(),
            "there is no file to name, and the variable may well come from the server"
        );
    }

    #[test]
    fn the_env_warning_says_where_the_values_have_to_come_from_instead() {
        assert!(
            UNREAD_ENV_ADVICE.iter().any(|l| l.contains("ssh session")),
            "the environment that decides this is on the server: {UNREAD_ENV_ADVICE:?}"
        );
        assert!(
            UNREAD_ENV_ADVICE.iter().any(|l| l.contains("empty string")),
            "the empty substitution is the part docker's own error hides: {UNREAD_ENV_ADVICE:?}"
        );
        assert!(
            UNREAD_ENV_ADVICE.iter().any(|l| l.contains("export")),
            "and one of them has to be an instruction: {UNREAD_ENV_ADVICE:?}"
        );
    }

    #[test]
    fn the_compose_argv_hands_the_raw_spellings_over_untouched() {
        let spec = parse(&["stack", "deploy", "-c", "../sibling/stack.yml", "st"]);

        assert_eq!(
            spec.as_compose_argv(),
            vec!["-f".to_string(), "../sibling/stack.yml".to_string()]
        );
    }
}
