use std::ffi::OsString;
use std::io::IsTerminal;
use std::ops::Range;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context, Result};

use crate::compose;
use crate::composepaths::{self, Direction, LocalPath, Shape};
use crate::config::Project;
use crate::footprint::{Entry, Footprint, Why};
use crate::lockfile::WorkspaceLock;
use crate::ssh::{Ssh, sh_quote};
use crate::sync;
use crate::ui::{self, fail};

// `down` only needs the compose files, which are already on the server.
const READ_ONLY: &[&str] = &[
    "config", "down", "events", "images", "logs", "ls", "port", "ps", "stats", "top", "version",
    "wait",
];

// Compose reads the workspace tree while these run, so the lock is held throughout.
const TREE_READERS: &[&str] = &[
    "build", "cp", "create", "pull", "push", "restart", "run", "start", "up",
];

// `bridge convert` is absent: it writes a directory tree, which no stream carries.
const STREAMED_OUTPUT: &[&str] = &["config", "export"];

pub fn run(globals: &[String], argv: Vec<OsString>) -> Result<ExitCode> {
    let mut args = globals.to_vec();
    args.extend(decode_args(argv)?);
    let crate::config::Bound {
        project,
        ssh,
        dest,
        mut footprint,
    } = crate::config::bind(&args)?;

    let subcommand = project.inv.subcommand.clone().unwrap_or_default();
    let subcommand = subcommand.as_str();

    let mut sub_args = project.inv.args.clone();
    let found = composepaths::scan(&project.inv.cwd, &sub_args, project.inv.subcommand_at)?;
    let spots = composepaths::output_spots(&sub_args, project.inv.subcommand_at);
    let streamed = streamed_output(subcommand, &found, &spots);
    let travelling: Vec<LocalPath> = found
        .iter()
        .filter(|p| !spots.iter().any(|(index, _)| *index == p.index))
        .cloned()
        .collect();
    carry(&mut footprint, &travelling, &mut sub_args, subcommand);
    let stack_id = crate::intent::stack_id(&dest, &project.compose_identity());
    let complained = crate::agent::stack_complaint(&stack_id, subcommand);
    if let Some(said) = &complained {
        ui::warn(said);
    }
    // Even `ps` and `down` parse the compose files, so skip only once the workspace is populated.
    let state = project.state_key(&dest);
    let read_only = READ_ONLY.contains(&subcommand) && crate::invocation::ever_synced(&state);

    // Declared before running so a half-started stack is tended; `was_live` rolls back.
    let wanted = match subcommand {
        "up" => Some(true),
        "down" => Some(false),
        _ => None,
    };
    let mut intent = wanted.map(|live| IntentGuard::declare(&project, &dest, live));

    let mut lock = None;
    if !read_only {
        let guard = WorkspaceLock::acquire(project.workspace_id())?;
        // Separate budgets: the compose command between the legs may run for hours.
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
        lock = Some(guard);
    }
    // Interactive commands may run for hours; only tree-reading commands keep sync blocked.
    if !TREE_READERS.contains(&subcommand) {
        lock = None;
    }

    if STREAMED_OUTPUT.contains(&subcommand) {
        // Spans remain valid: `carry` rewrote none of these paths, and rewrites stay inside a word.
        let stripped = strip_output(&sub_args, &streamed.strip);
        // Never a TTY: a pty would corrupt the `export` tar stream.
        let (cmd, redacted) = compose_ssh_command(&ssh, &project, &dest, &stripped, Some(false))?;
        let named = format!("compose {subcommand}");
        let on_terminal = match subcommand {
            "export" => crate::bridge::OnTerminal::Refuse { command: &named },
            _ => crate::bridge::OnTerminal::Print,
        };
        crate::intent::nudge(&stack_id);
        drop(lock);
        return crate::bridge::land(
            cmd,
            &redacted,
            streamed.landing.as_ref().map(|out| out.path.as_path()),
            on_terminal,
        );
    }

    let status = exec_remote_compose(&ssh, &project, &dest, &sub_args)?;

    // Settled here rather than in the guard's `Drop`, so the nudge below sees the final answer.
    if let Some(guard) = intent.take() {
        guard.settle(declaration_holds(&status, subcommand, &project, &ssh));
    }

    if complained.is_none()
        && let Some(said) = crate::agent::stack_complaint_after(&stack_id)
    {
        ui::warn(&said);
    }

    // Nudged before the pull so ports can come home while it runs.
    crate::intent::nudge(&stack_id);

    // Never fatal: the command's own exit code is what the user asked for.
    if !read_only {
        // Re-take the lock: the pull writes ledger and common-content records it orders.
        let held = match lock.take() {
            Some(guard) => Ok(guard),
            None => WorkspaceLock::acquire(project.workspace_id()),
        };
        match held {
            Ok(guard) => {
                lock = Some(guard);
                if let Err(e) = sync::pull_back(
                    &project,
                    &footprint,
                    &ssh,
                    true,
                    &crate::proc::Budget::new(crate::proc::RECONCILE),
                    None,
                ) {
                    ui::render_error(&e);
                }
            }
            Err(e) => ui::render_error(&e),
        }
    }
    drop(lock);

    // ssh's own 255 is indistinguishable from compose's; streamed output makes a retry unsafe.
    crate::docker::status_code(status)
}

// Restored on every early exit between declaration and verdict; the intent has no TTL.
struct IntentGuard {
    desired: crate::intent::Desired,
    previous: Option<crate::intent::Desired>,
    armed: bool,
}

impl IntentGuard {
    fn declare(project: &Project, dest: &str, live: bool) -> Self {
        let desired = crate::intent::Desired::of(project, dest, &project.compose_identity(), live);
        let previous = crate::intent::declare(&desired);
        IntentGuard {
            desired,
            previous,
            armed: true,
        }
    }

    fn settle(mut self, held: bool) {
        self.armed = false;
        if !held {
            self.restore();
            return;
        }
        // The declaration may be retired offline mid-run; a command that held restores it.
        if crate::intent::read_desired(&self.desired.stack_id()).is_none() {
            let _ = crate::intent::declare(&self.desired);
        }
    }

    fn restore(&self) {
        let restored = self.previous.clone().unwrap_or_else(|| {
            let mut idle = self.desired.clone();
            idle.live = false;
            idle.updated_unix = crate::intent::now_unix();
            idle
        });
        crate::intent::restore(&self.desired.stack_id(), &restored);
    }
}

impl Drop for IntentGuard {
    fn drop(&mut self) {
        if self.armed {
            self.restore();
        }
    }
}

// For `up`, process success and lifecycle ownership differ; Compose path labels decide.
fn declaration_holds(
    status: &std::process::ExitStatus,
    subcommand: &str,
    project: &Project,
    ssh: &Ssh,
) -> bool {
    if subcommand != "up" {
        return status.success();
    }
    match compose::stack_containers(project, ssh) {
        Ok(labels) => {
            let use_of_workspace =
                compose::workspace_use(&labels, &project.remote_workspace_root());
            match use_of_workspace {
                compose::WorkspaceUse::All => {
                    if !status.success() {
                        ui::warn(&format!(
                            "compose reported failure, but all {} container(s) of this stack use the new workspace — Ulak is keeping it live, so sync and forwarded ports stay",
                            labels.len()
                        ));
                        ui::dim(&format!(
                            "    see them: {}",
                            crate::management::compose_command_here_as(
                                project,
                                &project.compose_identity(),
                                &["ps", "-a"],
                            )
                        ));
                        ui::dim(&format!(
                            "    take them down: {}",
                            crate::management::compose_command_here_as(
                                project,
                                &project.compose_identity(),
                                &["down"],
                            )
                        ));
                    }
                }
                compose::WorkspaceUse::Other => {
                    ui::warn(
                        "compose finished without moving this project's existing containers: they all use a different workspace — Ulak did not declare this one live, so it will not sync the wrong bytes",
                    );
                    let up = crate::management::compose_command_here_as(
                        project,
                        &project.compose_identity(),
                        &["up", "-d", "--force-recreate", "--remove-orphans"],
                    );
                    ui::dim(&format!("    move the whole stack here: {up}"));
                }
                compose::WorkspaceUse::Mixed => {
                    ui::warn(
                        "this Docker project is split across old and new workspaces — Ulak did not assign the mixed stack to this workspace",
                    );
                    let up = crate::management::compose_command_here_as(
                        project,
                        &project.compose_identity(),
                        &["up", "-d", "--force-recreate", "--remove-orphans"],
                    );
                    ui::dim(&format!("    make every container agree: {up}"));
                }
                compose::WorkspaceUse::Absent => {
                    if status.success() {
                        ui::warn(
                            "compose reported success but left no containers for this project — Ulak did not leave it declared live",
                        );
                    }
                }
            }
            up_declaration_holds(use_of_workspace)
        }
        Err(e) => {
            ui::warn(&format!(
                "Ulak could not verify which workspace this project's containers use, so it did not declare this one live: {}",
                ui::flatten(&e)
            ));
            let up = crate::management::compose_command_here_as(
                project,
                &project.compose_identity(),
                &["up", "-d"],
            );
            ui::dim(&format!(
                "    the containers are untouched; declare them again: {up}"
            ));
            false
        }
    }
}

fn up_declaration_holds(use_of_workspace: compose::WorkspaceUse) -> bool {
    use_of_workspace == compose::WorkspaceUse::All
}

fn decode_args(argv: Vec<OsString>) -> Result<Vec<String>> {
    argv.into_iter()
        .map(|a| {
            a.into_string().map_err(|bad| {
                fail!("argument {:?} is not valid UTF-8", bad)
                    .now("re-run with UTF-8 arguments")
                    .into_err()
            })
        })
        .collect()
}

#[derive(Debug, Default)]
struct Streamed {
    landing: Option<LocalPath>,
    strip: Vec<(usize, Range<usize>)>,
}

// pflag's last `-o` wins; every earlier occurrence must still come out of argv.
fn streamed_output(
    subcommand: &str,
    found: &[LocalPath],
    spots: &[(usize, Range<usize>)],
) -> Streamed {
    if !STREAMED_OUTPUT.contains(&subcommand) {
        return Streamed::default();
    }
    let Some((last, earlier)) = spots.split_last() else {
        return Streamed::default();
    };
    match found
        .iter()
        .find(|p| p.index == last.0 && p.direction == Direction::Write)
    {
        Some(landing) => Streamed {
            landing: Some(landing.clone()),
            strip: spots.to_vec(),
        },
        None => Streamed {
            landing: None,
            strip: earlier.to_vec(),
        },
    }
}

// Highest index first: removing a word shifts every later index.
fn strip_output(args: &[String], at: &[(usize, Range<usize>)]) -> Vec<String> {
    let mut out = args.to_vec();
    let mut spots = at.to_vec();
    spots.sort_by_key(|(index, _)| std::cmp::Reverse(*index));
    for (index, span) in spots {
        if span.start == 0 {
            out.drain(index - 1..=index);
        } else {
            out.remove(index);
        }
    }
    out
}

// Missing paths the server may write get no rsync rule (see
// `runspec::missing_sources_stayed_there`), so they are warned about instead.
fn carry(footprint: &mut Footprint, found: &[LocalPath], args: &mut [String], subcommand: &str) {
    let anchor = footprint.anchor.clone();
    let whole = footprint.whole_anchor;
    let mut carried: Vec<LocalPath> = Vec::new();
    for path in found {
        if !path.path.starts_with(&anchor) {
            ui::warn(&format!(
                "{} {} is outside {} — compose will use the server's own path, not this one",
                path.flag,
                path.path.display(),
                anchor.display()
            ));
            continue;
        }
        let exists = path.path.exists();
        if !exists && may_be_written(path) && !whole {
            ui::warn(&format!(
                "{} is not here, so compose will make it on the SERVER — and nothing written into it comes back",
                path.path.display()
            ));
            ui::dim("    create it here and run again");
        }
        carried.push(path.clone());
        if !exists {
            continue;
        }
        // Pinned so `.dockerignore` cannot exclude it; before the dedup so build contexts
        // still get the exemption.
        footprint.pinned.push(path.path.clone());
        let is_dir = match path.shape {
            Shape::Dir => true,
            Shape::File => false,
            Shape::Either => path.path.is_dir(),
        };
        if footprint
            .entries
            .iter()
            .any(|e| e.local == path.path && e.is_dir == is_dir)
        {
            continue;
        }
        footprint.whole_anchor |= is_dir && path.path == anchor;
        footprint.entries.push(Entry {
            local: path.path.clone(),
            is_dir,
            exists,
            empty: is_dir && std::fs::read_dir(&path.path).is_ok_and(|mut d| d.next().is_none()),
            why: why(path.flag),
            service: format!("compose {subcommand}"),
            writable: path.direction == Direction::Write,
        });
    }
    footprint.entries.sort_by(|a, b| a.local.cmp(&b.local));
    footprint.pinned.sort();
    footprint.pinned.dedup();
    composepaths::rewrite(args, &carried, |p| anchor_relative(&anchor, &p.path));
}

// A `-v` resolves as `Direction::Read`, but the container writes into bind sources.
fn may_be_written(path: &LocalPath) -> bool {
    path.direction == Direction::Write || why(path.flag) == Why::Volume
}

fn why(flag: &str) -> Why {
    match flag {
        "-v" | "--volume" => Why::Volume,
        "--env-from-file" => Why::EnvFile,
        "--ssh" => Why::Secret,
        _ => Why::Config,
    }
}

// Anchored at the workspace root (compose's project dir), unlike `docker.rs::remote_workdir`.
// The `./` keeps a bare name from reading as a named volume.
fn anchor_relative(anchor: &Path, target: &Path) -> String {
    match target.strip_prefix(anchor) {
        Ok(rel) if rel.as_os_str().is_empty() => ".".into(),
        Ok(rel) => format!("./{}", rel.display()),
        Err(_) => target.display().to_string(),
    }
}

// `tty: Some(false)` never adds -t: a backgrounded `ssh -t` steals Ctrl-C from the terminal.
pub fn compose_ssh_command(
    ssh: &Ssh,
    project: &Project,
    dest: &str,
    args: &[String],
    tty: Option<bool>,
) -> Result<(std::process::Command, String)> {
    let mut remote = compose::remote_prefix(project)?;
    let mut remote_redacted = remote.clone();
    for (a, safe) in args.iter().zip(redact_kv(args)) {
        remote.push(' ');
        remote.push_str(&sh_quote(a));
        remote_redacted.push(' ');
        remote_redacted.push_str(&sh_quote(&safe));
    }
    let mut cmd = ssh.command();
    let want_tty =
        tty.unwrap_or_else(|| std::io::stdin().is_terminal() && std::io::stdout().is_terminal());
    if want_tty {
        cmd.arg("-t");
    }
    cmd.arg("--").arg(dest).arg(&remote);
    Ok((cmd, remote_redacted))
}

fn exec_remote_compose(
    ssh: &Ssh,
    project: &Project,
    dest: &str,
    args: &[String],
) -> Result<std::process::ExitStatus> {
    // A user `-p` was captured before the subcommand, so later `-p`s belong to the subcommand.
    let (mut cmd, remote_redacted) = compose_ssh_command(ssh, project, dest, args, None)?;
    let status = cmd.status().context("cannot spawn ssh for compose")?;
    record_ssh_audit(&cmd, &remote_redacted, status.code());
    Ok(status)
}

// Every compose-carrying ssh must be audited here.
pub fn record_ssh_audit(cmd: &std::process::Command, redacted_remote: &str, exit: Option<i32>) {
    let mut argv = vec![cmd.get_program().to_string_lossy().into_owned()];
    argv.extend(cmd.get_args().map(|a| a.to_string_lossy().into_owned()));
    if let Some(last) = argv.last_mut() {
        *last = redacted_remote.to_string();
    }
    crate::audit::record("ssh", &argv, exit);
}

// The flag list is passed in: `-p` is a password to `login` and a port to `run`.
pub fn redact_argv(args: &[String], secret_flags: &[&str]) -> Vec<String> {
    let kv = redact_kv(args);
    let mut out = Vec::with_capacity(args.len());
    let mut hide_next = false;
    for (a, safe) in args.iter().zip(kv) {
        if std::mem::take(&mut hide_next) {
            out.push("***".into());
            continue;
        }
        match a.split_once('=') {
            Some((flag, _)) if secret_flags.contains(&flag) => out.push(format!("{flag}=***")),
            _ if secret_flags.contains(&a.as_str()) => {
                hide_next = true;
                out.push(a.clone());
            }
            // pflag: `-phunter2` is `-p hunter2`.
            _ => match attached_short(a, secret_flags) {
                Some(flag) => out.push(format!("{flag}***")),
                None => out.push(safe),
            },
        }
    }
    out
}

pub fn attached_short<'a>(arg: &str, flags: &[&'a str]) -> Option<&'a str> {
    flags
        .iter()
        .copied()
        .find(|f| f.len() == 2 && f.starts_with('-') && arg.len() > 2 && arg.starts_with(f))
}

// `audit.rs` keeps the same list for its whole-command-line gate.
const KV_FLAGS: &[&str] = &[
    "-e",
    "--env",
    "-l",
    "--label",
    "--build-arg",
    "--annotation",
];

fn redact_kv(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut pair_follows = false;
    for a in args {
        let vouched = pair_follows;
        pair_follows = KV_FLAGS.contains(&a.as_str());
        out.push(redact_env_arg(a, vouched));
    }
    out
}

fn redact_env_arg(a: &str, vouched: bool) -> String {
    if let Some((flag, pair)) = a.split_once('=')
        && KV_FLAGS.contains(&flag)
    {
        return format!("{flag}={}", hide_value(pair, true));
    }
    // Short flags and bundles (`-eK=V`, `-iteK=V`) set K too; keep up to the first `=`.
    if a.starts_with('-') && !a.starts_with("--") {
        return hide_value(a, true);
    }
    hide_value(a, vouched)
}

fn hide_value(word: &str, vouched: bool) -> String {
    match word.split_once('=') {
        Some((key, _))
            if !key.is_empty()
                && (vouched || key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')) =>
        {
            format!("{key}=***")
        }
        _ => word.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_that_held_puts_back_a_declaration_retired_underneath_it() {
        let desired = crate::intent::Desired {
            schema: crate::intent::SCHEMA,
            live: true,
            workspace_id: "checkout-a".into(),
            workspace_namespace: "client-a".into(),
            destination: format!("raced-server-{}", std::process::id()),
            identity: "api".into(),
            cwd: "/checkout/a".into(),
            argv_globals: Vec::new(),
            compose_env: std::collections::BTreeMap::new(),
            updated_unix: 1,
        };
        let id = desired.stack_id();

        let guard = IntentGuard {
            desired: desired.clone(),
            previous: crate::intent::declare(&desired),
            armed: true,
        };
        std::fs::remove_dir_all(crate::intent::stack_dir_path(&id).unwrap()).unwrap();
        guard.settle(true);
        assert!(
            crate::intent::read_desired(&id).is_some_and(|d| d.live),
            "an up that succeeded leaves its declaration"
        );

        let guard = IntentGuard {
            desired: desired.clone(),
            previous: None,
            armed: true,
        };
        std::fs::remove_dir_all(crate::intent::stack_dir_path(&id).unwrap()).unwrap();
        guard.settle(false);
        assert!(
            crate::intent::read_desired(&id).is_none(),
            "an up that failed restores nothing over a retirement"
        );
    }

    #[test]
    fn an_up_declaration_requires_every_container_to_use_the_new_workspace() {
        assert!(up_declaration_holds(compose::WorkspaceUse::All));
        for not_ours in [
            compose::WorkspaceUse::Absent,
            compose::WorkspaceUse::Other,
            compose::WorkspaceUse::Mixed,
        ] {
            assert!(!up_declaration_holds(not_ours), "{not_ours:?}");
        }
    }

    #[test]
    fn the_compose_route_answers_its_exit_code_where_every_other_route_does() {
        let mine = include_str!("passthrough.rs");
        assert!(
            mine.contains("crate::docker::status_code(status)"),
            "the compose route grew its own exit-code arithmetic again"
        );
        // Spelled at runtime so this test does not match itself.
        let flat = format!("ExitCode::from({})", 130);
        assert!(
            !mine.contains(&flat),
            "a flat 130 is SIGINT's number told about every signal"
        );
    }

    // The compose child deliberately has no `proc::Budget`: `up --wait` may take minutes.
    #[test]
    fn the_compose_child_runs_under_no_clock_of_ulaks_own() {
        let mine = include_str!("passthrough.rs");
        let at = mine
            .find("fn exec_remote_compose(")
            .expect("this test is named after that function");
        let body = &mine[at..];
        let end = body.find("\n}\n").expect("a function has an end");
        let body = &body[..end];
        assert!(
            body.contains(".status()"),
            "the compose child stopped running on a bare status()"
        );
        for clock in ["run_bounded", "Budget", "timeout"] {
            assert!(
                !body.contains(clock),
                "a {clock} appeared around the compose child — a stack coming up \
                 legitimately takes as long as it takes, and the two sync legs are \
                 budgeted separately for exactly that reason"
            );
        }
    }

    #[test]
    fn a_path_the_subcommand_named_overrides_a_build_that_ignores_it() {
        let temp = tempfile::tempdir().unwrap();
        let anchor = temp.path().canonicalize().unwrap();
        std::fs::write(anchor.join("deploy.pem"), "KEY").unwrap();
        std::fs::create_dir(anchor.join("data")).unwrap();

        let mut fp = Footprint {
            anchor: anchor.clone(),
            entries: Vec::new(),
            server_refs: Vec::new(),
            whole_anchor: false,
            contexts: Vec::new(),
            pinned: Vec::new(),
            model_json: String::new(),
        };
        for (subcommand, spelled, want) in [
            (
                "build",
                vec!["build", "--ssh", "default=./deploy.pem"],
                "deploy.pem",
            ),
            ("run", vec!["run", "-v", "./data:/data", "web"], "data"),
        ] {
            let mut args: Vec<String> = spelled.iter().map(|s| s.to_string()).collect();
            let found = composepaths::scan(&anchor, &args, Some(0)).unwrap();
            assert_eq!(found.len(), 1, "{spelled:?} is what this test is built on");

            carry(&mut fp, &found, &mut args, subcommand);
            assert!(
                fp.pinned.iter().any(|p| p.ends_with(want)),
                "{want} was entered but not pinned, so a build's ignore file can \
                 still drop it: {:?}",
                fp.pinned
            );
        }
        assert!(
            fp.pinned.windows(2).all(|w| w[0] < w[1]),
            "sorted and deduped: {:?}",
            fp.pinned
        );
    }

    #[test]
    fn a_bind_source_that_is_not_here_yet_is_one_the_server_will_write_into() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().canonicalize().unwrap();

        let cases: &[(&[&str], bool, &str)] = &[
            (
                &["run", "-v", "./backup:/backup", "web"],
                true,
                "a bind source is read-write to docker",
            ),
            (
                &["run", "--volume=./backup:/backup", "web"],
                true,
                "the same flag spelled long",
            ),
            (
                &["cp", "web:/etc/hosts", "./out/hosts"],
                true,
                "cp's DEST_PATH was already covered",
            ),
            (
                &["run", "--env-from-file", "./missing.env", "web"],
                false,
                "compose READS this one — a missing file is compose's own error to report",
            ),
        ];
        for (spelled, want, why_) in cases {
            let args: Vec<String> = spelled.iter().map(|s| s.to_string()).collect();
            let found = composepaths::scan(&cwd, &args, Some(0)).unwrap();
            assert_eq!(found.len(), 1, "{spelled:?} is what this test is built on");
            assert_eq!(may_be_written(&found[0]), *want, "{spelled:?}: {why_}");
        }
    }

    #[test]
    fn read_only_set_is_sorted_and_known() {
        let mut sorted = READ_ONLY.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, READ_ONLY);
        assert!(READ_ONLY.contains(&"logs"));
        assert!(!READ_ONLY.contains(&"up"));
        assert!(!READ_ONLY.contains(&"exec"));
    }

    #[test]
    fn env_args_are_redacted_before_quoting() {
        assert_eq!(
            redact_env_arg("DB_PASSWORD=s3cret", false),
            "DB_PASSWORD=***"
        );
        assert_eq!(redact_env_arg("--flag=value", false), "--flag=value");
        assert_eq!(redact_env_arg("plain", false), "plain");
        assert_eq!(
            redact_env_arg("com.acme.token=s3cret", true),
            "com.acme.token=***"
        );
    }

    #[test]
    fn the_redacted_twin_holds_no_secret_in_any_spelling() {
        let spellings: &[(&[&str], &str)] = &[
            (
                &["run", "--env", "DB_PASSWORD=s3cret", "web"],
                "DB_PASSWORD",
            ),
            (&["run", "--env=DB_PASSWORD=s3cret", "web"], "DB_PASSWORD"),
            (&["run", "-e", "DB_PASSWORD=s3cret", "web"], "DB_PASSWORD"),
            (&["run", "-eDB_PASSWORD=s3cret", "web"], "DB_PASSWORD"),
            (&["run", "-ite", "DB_PASSWORD=s3cret", "web"], "DB_PASSWORD"),
            (&["run", "-iteDB_PASSWORD=s3cret", "web"], "DB_PASSWORD"),
            (
                &["build", "--label", "com.acme.token=s3cret", "."],
                "com.acme.token",
            ),
            (
                &["build", "--label=com.acme.token=s3cret", "."],
                "com.acme.token",
            ),
            (&["build", "-lcom.acme.token=s3cret", "."], "com.acme.token"),
            (&["build", "--build-arg=NPM_TOKEN=s3cret", "."], "NPM_TOKEN"),
        ];
        for (args, key) in spellings {
            let twin = redact_argv(&v(args), &[]).join(" ");
            assert!(!twin.contains("s3cret"), "{args:?} leaked: {twin}");
            assert!(twin.contains(key), "{args:?} lost the key: {twin}");
        }
    }

    #[test]
    fn the_shape_of_a_command_survives_the_twin() {
        let twin = redact_argv(
            &v(&[
                "run",
                "--filter=dangling",
                "-p8080:80",
                "-v/data:/data",
                "--mount=type=bind,source=/a,target=/b",
            ]),
            &[],
        );
        assert_eq!(
            twin,
            v(&[
                "run",
                "--filter=dangling",
                "-p8080:80",
                "-v/data:/data",
                "--mount=type=bind,source=/a,target=/b",
            ])
        );
    }

    #[test]
    fn non_utf8_args_are_rejected_kindly() {
        use std::os::unix::ffi::OsStringExt;
        let bad = OsString::from_vec(vec![0x66, 0xff]);
        let err = decode_args(vec![bad]).unwrap_err();
        assert!(err.to_string().contains("not valid UTF-8"));
    }

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_pull_after_a_command_takes_the_workspace_lock_back_first() {
        let source = include_str!("passthrough.rs");
        let released = source.find("        lock = None;").unwrap();
        let retaken = source[released..]
            .find("None => WorkspaceLock::acquire(project.workspace_id()),")
            .map(|at| released + at)
            .expect("the lock is taken back after an interactive command");
        let pulled = source[released..]
            .find("if let Err(e) = sync::pull_back(")
            .map(|at| released + at)
            .unwrap();
        assert!(
            retaken < pulled,
            "the lock must be held before the pull starts"
        );
    }

    #[test]
    fn tree_readers_and_read_only_stay_sorted_and_disjoint_where_it_matters() {
        let mut sorted = TREE_READERS.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, TREE_READERS);
        assert!(TREE_READERS.contains(&"cp"));
        assert!(!READ_ONLY.contains(&"cp"));
    }

    #[test]
    fn only_config_and_export_answer_with_a_stream() {
        assert!(STREAMED_OUTPUT.contains(&"config"));
        assert!(STREAMED_OUTPUT.contains(&"export"));
        assert!(!STREAMED_OUTPUT.contains(&"bridge"));
    }

    #[test]
    fn a_streamed_output_flag_is_taken_back_out_of_argv() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().canonicalize().unwrap();
        for spelling in [
            v(&["config", "-o", "rendered.yaml"]),
            v(&["config", "--output", "rendered.yaml"]),
            v(&["config", "--output=rendered.yaml"]),
            v(&["config", "-orendered.yaml"]),
        ] {
            let out = streamed(&cwd, "config", &spelling);
            let landing = out.landing.expect("config -o is a stream");
            assert_eq!(landing.path, cwd.join("rendered.yaml"), "{spelling:?}");
            assert_eq!(
                strip_output(&spelling, &out.strip),
                v(&["config"]),
                "the flag must not reach the server, or compose writes it there: {spelling:?}"
            );
        }
    }

    fn streamed(cwd: &Path, subcommand: &str, args: &[String]) -> Streamed {
        let found = composepaths::scan(cwd, args, Some(0)).unwrap();
        let spots = composepaths::output_spots(args, Some(0));
        streamed_output(subcommand, &found, &spots)
    }

    #[test]
    fn a_subcommand_with_no_output_flag_is_not_a_stream() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().canonicalize().unwrap();
        let out = streamed(&cwd, "config", &v(&["config"]));
        assert!(out.landing.is_none());
        assert!(out.strip.is_empty());
        let out = streamed(&cwd, "config", &v(&["config", "-o", "-"]));
        assert!(out.landing.is_none());
        assert!(out.strip.is_empty());
    }

    #[test]
    fn a_repeated_output_flag_is_read_to_the_last_one_and_none_are_forwarded() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().canonicalize().unwrap();
        for spelling in [
            v(&["config", "-o", "first.yml", "-o", "second.yml"]),
            v(&["config", "-o", "first.yml", "--output=second.yml"]),
            v(&["config", "-ofirst.yml", "-o", "second.yml"]),
            v(&["config", "--output", "first.yml", "-osecond.yml"]),
            v(&["config", "-o", "a.yml", "-o", "b.yml", "-o", "second.yml"]),
        ] {
            let out = streamed(&cwd, "config", &spelling);
            let landing = out.landing.as_ref().expect("a repeated -o still lands");
            assert_eq!(landing.path, cwd.join("second.yml"), "{spelling:?}");
            assert_eq!(
                strip_output(&spelling, &out.strip),
                v(&["config"]),
                "an -o survived into argv, so the server opens it: {spelling:?}"
            );
        }
    }

    #[test]
    fn a_last_output_flag_this_machine_cannot_land_takes_only_the_others_out() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().canonicalize().unwrap();

        let args = v(&["config", "-o", "rendered.yaml", "-o", "-"]);
        let out = streamed(&cwd, "config", &args);
        assert!(out.landing.is_none());
        assert_eq!(strip_output(&args, &out.strip), v(&["config", "-o", "-"]));

        let args = v(&["config", "-o", "rendered.yaml", "-o", "~/there.yaml"]);
        let out = streamed(&cwd, "config", &args);
        assert!(out.landing.is_none());
        assert_eq!(
            strip_output(&args, &out.strip),
            v(&["config", "-o", "~/there.yaml"])
        );

        let args = v(&["config", "-o", "-", "-o", "rendered.yaml"]);
        let out = streamed(&cwd, "config", &args);
        assert_eq!(
            out.landing.as_ref().map(|p| p.path.clone()),
            Some(cwd.join("rendered.yaml"))
        );
        assert_eq!(strip_output(&args, &out.strip), v(&["config"]));
    }

    #[test]
    fn a_path_is_respelled_against_the_anchor_not_the_directory_it_was_typed_in() {
        let anchor = Path::new("/w/proj");
        assert_eq!(
            anchor_relative(anchor, Path::new("/w/proj/sub/subfile.txt")),
            "./sub/subfile.txt"
        );
        assert_eq!(anchor_relative(anchor, Path::new("/w/proj/data")), "./data");
        assert_eq!(anchor_relative(anchor, Path::new("/w/proj")), ".");
    }

    #[test]
    fn a_respelled_bind_source_never_comes_out_as_a_named_volume() {
        let spelled = anchor_relative(Path::new("/w/proj"), Path::new("/w/proj/app"));
        assert!(
            spelled.starts_with("./"),
            "{spelled} would be a volume name"
        );
    }

    #[test]
    fn each_carried_flag_keeps_the_vocabulary_doctor_already_speaks() {
        assert_eq!(why("-v"), Why::Volume);
        assert_eq!(why("--volume"), Why::Volume);
        assert_eq!(why("--env-from-file"), Why::EnvFile);
        assert_eq!(why("--ssh"), Why::Secret);
        assert_eq!(why("SRC_PATH"), Why::Config);
        assert_eq!(why("--templates"), Why::Config);
    }
}
