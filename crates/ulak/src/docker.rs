//! Dispatch for `ulak docker`; the route for each command is read from `catalog`.

use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};

use crate::catalog::{self, Resolved, Route};
use crate::config::{Project, Workspace};
use crate::dockerignore::BuildContext;
use crate::footprint::{Entry, Footprint, Why};
use crate::lockfile::WorkspaceLock;
use crate::ssh::{Ssh, sh_quote};
use crate::sync;
use crate::ui::{self, fail};

pub fn dispatch(globals: &[String], argv: Vec<OsString>) -> Result<ExitCode> {
    let args = decode_args(argv)?;

    if let Some(path) = help_request(&args) {
        print!("{}", catalog::help(&path)?);
        return Ok(ExitCode::SUCCESS);
    }

    let resolved = catalog::resolve(&args)?;
    refuse_a_password_on_the_command_line(&resolved)?;
    let branch = resolved.entry.name();
    match resolved.entry.route {
        // A trailing word here is a flag the walk could not step over; a listing with exit 0 would read
        // as success in CI.
        Route::Family
            if resolved
                .tail()
                .iter()
                .all(|a| a == "-h" || a == "--help" || a == "help") =>
        {
            let path: Vec<&str> = resolved.entry.path.to_vec();
            print!("{}", catalog::help(&path)?);
            Ok(ExitCode::SUCCESS)
        }
        Route::Family => {
            let stray = resolved.tail().first().cloned().unwrap_or_default();
            Err(
                fail!("`docker {branch}` is a group of commands, and `{stray}` is not one of them")
                    .now(format!(
                        "a flag here hides the command from Ulak — put it after: ulak docker {branch} <command> {stray} …"
                    ))
                    .now(format!("`ulak docker help {branch}` lists them"))
                    .into_err(),
            )
        }
        Route::Compose => {
            // Compose builds its own prefix on the far side, so globals are refused rather than dropped.
            if resolved.globals > 0 {
                let stray = resolved.argv[..resolved.globals].join(" ");
                return Err(fail!("`{stray}` cannot come before `compose`")
                    .now(format!(
                        "Compose has its own globals: ulak docker compose {stray} …"
                    ))
                    .into_err());
            }
            let tail = resolved.tail().iter().map(OsString::from).collect();
            crate::passthrough::run(globals, tail)
        }
        Route::Build => {
            reject_compose_globals(globals, &branch)?;
            build(&resolved)
        }
        Route::Bake => {
            reject_compose_globals(globals, &branch)?;
            bake(&resolved)
        }
        Route::Stack => {
            reject_compose_globals(globals, &branch)?;
            crate::stack::run(&resolved)
        }
        // Forwards argv untouched: safe only because `catalog::resolve` already refused flags that open
        // a file here (`exec --env-file`, `swarm ca --ca-cert`, `imagetools create -f`).
        Route::Daemon | Route::Stream => {
            reject_compose_globals(globals, &branch)?;
            let remote = if catalog::only_reads(resolved.entry) {
                Remote::open_reading()?
            } else {
                Remote::open()?
            };
            status_code(remote.docker_with_stdin(
                &resolved.argv,
                None,
                tty_for(&resolved),
                resolved.entry.secret_flags,
                stdin_for(&resolved),
            )?)
        }
        Route::Bridge(kind) => {
            reject_compose_globals(globals, &branch)?;
            crate::bridge::run(&resolved, kind)
        }
        Route::Footprint => {
            reject_compose_globals(globals, &branch)?;
            crate::runspec::run(&resolved)
        }
        Route::Policy => {
            reject_compose_globals(globals, &branch)?;
            crate::policy::run(&resolved)
        }
        Route::Trace => {
            reject_compose_globals(globals, &branch)?;
            crate::trace::run(&resolved)
        }
        Route::Excluded(why) => Err(fail!("`docker {branch}` is not carried to the server")
            .now(why)
            .into_err()),
        Route::Planned(missing) => Err(fail!("`docker {branch}` does not work through Ulak yet")
            .now(missing)
            .now("if this one blocks you, say so — it is mapped, not forgotten")
            .into_err()),
    }
}

/// Refused rather than redacted: `Remote::spell` builds one shell string, visible in the server's `ps`.
fn refuse_a_password_on_the_command_line(resolved: &Resolved) -> Result<()> {
    if resolved.entry.path != ["login"] {
        return Ok(());
    }
    // All four pflag spellings, including `-phunter2`.
    const PASSWORD: &[&str] = &["-p", "--password"];
    let named = resolved.tail().iter().find_map(|a| {
        let flag = a.split('=').next().unwrap_or(a);
        PASSWORD
            .contains(&flag)
            .then_some(flag)
            .or_else(|| crate::passthrough::attached_short(a, PASSWORD))
    });
    let Some(flag) = named else { return Ok(()) };
    Err(fail!("`docker login {flag}` would put your password in an argument list on the server")
        .now("pipe it instead: echo \"$TOKEN\" | ulak docker login -u <user> --password-stdin")
        .now("Ulak keeps it out of its own audit trail either way — what it cannot hide is `ps` on the far side")
        .into_err())
}

fn help_request(args: &[String]) -> Option<Vec<&str>> {
    match args.split_first() {
        None => Some(Vec::new()),
        Some((first, rest)) if first == "-h" || first == "--help" => rest.is_empty().then(Vec::new),
        Some((first, rest)) if first == "help" => Some(rest.iter().map(String::as_str).collect()),
        _ => None,
    }
}

/// The only commands where `-t` means a terminal; elsewhere it is `--timestamps` or a tag.
const TTY_FLAG_COMMANDS: &[&str] = &["run", "exec"];

/// A pty in front of a binary stdio proxy translates bytes.
const BINARY_STREAM_COMMANDS: &[&str] = &["dial-stdio"];

pub(crate) fn tty_for(resolved: &Resolved) -> Tty {
    let leaf = resolved.entry.path.last().copied().unwrap_or_default();
    if BINARY_STREAM_COMMANDS.contains(&leaf) {
        return Tty::Never;
    }
    if asked_for_a_tty(resolved) && std::io::stdin().is_terminal() {
        Tty::Force
    } else {
        Tty::Auto
    }
}

/// A cluster ends at the first of these, since the rest of the word is its value (`-eMODE=test`).
const VALUE_SHORTS: &[char] = &['a', 'c', 'e', 'h', 'l', 'm', 'p', 'u', 'v', 'w'];

fn asked_for_a_tty(resolved: &Resolved) -> bool {
    let leaf = resolved.entry.path.last().copied().unwrap_or_default();
    if !TTY_FLAG_COMMANDS.contains(&leaf) {
        return false;
    }
    // Only Docker's own flags, which stop at the first bare word: `exec db pg_dump -t users` must not
    // read pg_dump's `-t` as a TTY request.
    let mut asked = false;
    let mut detached = false;
    for arg in resolved
        .tail()
        .iter()
        .take_while(|a| a.starts_with('-') && a.as_str() != "--")
    {
        if let Some(cluster) = arg.strip_prefix('-').filter(|c| !c.starts_with('-')) {
            // Read the cluster a character at a time, stopping at a value flag; an `=` belongs to the letter
            // before it, so `-t=false` and `-i=true` ask for no pty.
            let mut rest = cluster;
            while let Some(ch) = rest.chars().next() {
                rest = &rest[ch.len_utf8()..];
                if let Some(value) = rest.strip_prefix('=') {
                    asked |= ch == 't' && crate::runspec::flag_bool(value);
                    detached |= ch == 'd' && crate::runspec::flag_bool(value);
                    break;
                }
                asked |= ch == 't';
                detached |= ch == 'd';
                if VALUE_SHORTS.contains(&ch) {
                    break;
                }
            }
            continue;
        }
        // Long booleans may be spelled `--detach=true`; `RunSpec::claim`'s table keeps this in step.
        let (name, value) = arg.split_once('=').unwrap_or((arg.as_str(), "true"));
        asked |= name == "--tty" && crate::runspec::flag_bool(value);
        detached |= name == "--detach" && crate::runspec::flag_bool(value);
    }
    // `-d` returns immediately: holding `ssh -t` open would CR LF the id in `$(…)`.
    asked && !detached
}

/// Commands whose far side reads stdin: interactive ones, prompts, every `prune` confirmation, and
/// `swarm unlock`, which reads its key from a piped stdin.
const STDIN_COMMANDS: &[&str] = &[
    "attach",
    "dial-stdio",
    "exec",
    "install",
    "login",
    "prune",
    "start",
    "unlock",
    "upgrade",
];

/// ssh drains its stdin even when nothing reads it, eating the next pipeline reader's input.
/// `/dev/null` only when stdin is not a terminal and the command does not read stdin.
fn stdin_for(resolved: &Resolved) -> std::process::Stdio {
    stdin_when(wants_this_terminals_stdin(resolved, false))
}

pub(crate) fn stdin_when(reads_stdin: bool) -> std::process::Stdio {
    if std::io::stdin().is_terminal() || reads_stdin {
        std::process::Stdio::inherit()
    } else {
        std::process::Stdio::null()
    }
}

fn wants_this_terminals_stdin(resolved: &Resolved, stdin_is_a_terminal: bool) -> bool {
    let leaf = resolved.entry.path.last().copied().unwrap_or_default();
    stdin_is_a_terminal || STDIN_COMMANDS.contains(&leaf)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tty {
    Auto,
    Never,
    Force,
}

/// A link to the server a daemon command addresses.
///
/// Deliberately built from a host selection and nothing else: a daemon
/// command needs no Compose model and no workspace transfer. Object ids,
/// labels and Go templates mean the same thing from any client, and may
/// name resources that do not belong to the workspace at all.
///
/// Which host is the workspace's answer (`open`). Only a command that
/// changes nothing on the server (`catalog::only_reads`) is also answered
/// outside every workspace (`open_reading`), from the layers no checkout
/// holds: one directory above a project whose `ulak.toml` names staging,
/// the global config may name production, and `rm -f web` typed there
/// must stay a refusal and not become production's.
pub struct Remote {
    pub ssh: Ssh,
}

impl Remote {
    pub fn open() -> Result<Remote> {
        Remote::to(&Workspace::locate()?.ssh_dest()?)
    }

    /// `open` for a command that only reads: a server is all it needs.
    pub fn open_reading() -> Result<Remote> {
        Remote::to(&crate::config::server_dest()?)
    }

    pub fn to(dest: &str) -> Result<Remote> {
        Ok(Remote {
            ssh: Ssh::new(dest)?,
        })
    }

    pub fn spell(
        &self,
        args: &[String],
        workdir: Option<&str>,
        tty: Tty,
        secret_flags: &[&str],
    ) -> (std::process::Command, String) {
        self.spell_on(self.ssh.command(), args, workdir, tty, secret_flags)
    }

    fn spell_on(
        &self,
        mut cmd: std::process::Command,
        args: &[String],
        workdir: Option<&str>,
        tty: Tty,
        secret_flags: &[&str],
    ) -> (std::process::Command, String) {
        let (remote, redacted) = remote_line(args, workdir, secret_flags);
        let want_tty = match tty {
            Tty::Force => true,
            Tty::Never => false,
            Tty::Auto => std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        };
        if want_tty {
            cmd.arg("-t");
        }
        cmd.arg("--").arg(&self.ssh.dest).arg(&remote);
        (cmd, redacted)
    }

    fn spell_forwarding(
        &self,
        args: &[String],
        workdir: Option<&str>,
        tty: Tty,
        secret_flags: &[&str],
        forwards: &[String],
    ) -> (std::process::Command, String) {
        let mut base = self.ssh.direct_command();
        base.args(["-o", "ExitOnForwardFailure=yes"]);
        for spec in forwards {
            base.arg("-L").arg(spec);
        }
        self.spell_on(base, args, workdir, tty, secret_flags)
    }

    /// Wrapped in `sh -c '…'` because the bridge's stdin carries a tar (no `sh -s`), and non-POSIX login
    /// shells must not parse the script.
    pub fn script(&self, remote: &str, tty: Tty) -> std::process::Command {
        let mut cmd = self.ssh.command();
        let want_tty = match tty {
            Tty::Force => true,
            Tty::Never => false,
            Tty::Auto => std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        };
        if want_tty {
            cmd.arg("-t");
        }
        cmd.arg("--")
            .arg(&self.ssh.dest)
            .arg(format!("sh -c {}", sh_quote(remote)));
        cmd
    }

    pub fn docker(
        &self,
        args: &[String],
        workdir: Option<&str>,
        tty: Tty,
        secret_flags: &[&str],
    ) -> Result<std::process::ExitStatus> {
        self.docker_with_stdin(
            args,
            workdir,
            tty,
            secret_flags,
            std::process::Stdio::inherit(),
        )
    }

    pub fn docker_with_stdin(
        &self,
        args: &[String],
        workdir: Option<&str>,
        tty: Tty,
        secret_flags: &[&str],
        stdin: std::process::Stdio,
    ) -> Result<std::process::ExitStatus> {
        let (mut cmd, redacted) = self.spell(args, workdir, tty, secret_flags);
        cmd.stdin(stdin);
        let status = cmd.status().context("cannot spawn ssh for docker")?;
        crate::passthrough::record_ssh_audit(&cmd, &redacted, status.code());
        Ok(status)
    }

    /// Never the shared master: its forwards outlive this process. `ExitOnForwardFailure` fails before
    /// the command runs instead of letting `localhost` answer from something else.
    pub fn docker_forwarding(
        &self,
        args: &[String],
        workdir: Option<&str>,
        tty: Tty,
        secret_flags: &[&str],
        stdin: std::process::Stdio,
        forwards: &[String],
    ) -> Result<std::process::ExitStatus> {
        let (mut cmd, redacted) = self.spell_forwarding(args, workdir, tty, secret_flags, forwards);
        cmd.stdin(stdin);
        let status = cmd.status().context("cannot spawn ssh for docker")?;
        crate::passthrough::record_ssh_audit(&cmd, &redacted, status.code());
        Ok(status)
    }
}

pub(crate) fn remote_line(
    args: &[String],
    workdir: Option<&str>,
    secret_flags: &[&str],
) -> (String, String) {
    let head = match workdir {
        Some(dir) => format!("mkdir -p {d} && cd {d} && docker", d = sh_quote(dir)),
        None => "docker".into(),
    };
    let mut remote = head.clone();
    let mut redacted = head;
    for (arg, safe) in args
        .iter()
        .zip(crate::passthrough::redact_argv(args, secret_flags))
    {
        remote.push(' ');
        remote.push_str(&sh_quote(arg));
        redacted.push(' ');
        redacted.push_str(&sh_quote(&safe));
    }
    (remote, redacted)
}

pub fn build(resolved: &Resolved) -> Result<ExitCode> {
    let mut args = resolved.argv.clone();
    let workspace = Workspace::locate()?;
    let remote = Remote::to(&workspace.ssh_dest()?)?;
    let ssh = remote.ssh.clone();
    let input = BuildInput::parse(&workspace.cwd, &args, resolved.tail_start)?;

    let Some(input) = input else {
        refuse_local_paths_without_a_context(&workspace.cwd, &args, resolved.tail_start)?;
        return status_code(remote.docker(&args, None, Tty::Auto, &[])?);
    };

    let anchor = crate::invocation::workspace_anchor(
        workspace.workspace_id(),
        build_anchor(&workspace, &input),
    );
    let mut footprint = Footprint {
        anchor: anchor.clone(),
        entries: Vec::new(),
        server_refs: Vec::new(),
        whole_anchor: false,
        contexts: Vec::new(),
        pinned: Vec::new(),
        model_json: String::new(),
    };
    input.extend_footprint(&mut footprint)?;
    input.rewrite_args(&workspace.cwd, &mut args);

    let extra = crate::buildflags::scan(&workspace.cwd, &args, resolved.tail_start)?;
    let (carried, elsewhere): (Vec<_>, Vec<_>) = extra
        .into_iter()
        .partition(|i| i.path.starts_with(&footprint.anchor));
    for input in &elsewhere {
        // Not widened: the anchor decides the remote layout.
        ui::warn(&format!(
            "{} ({}) is outside this workspace, so it is read on the server, not here",
            input.path.display(),
            input.flag
        ));
    }
    let mut outputs = Outputs::new();
    carry_build_inputs(&carried, &mut footprint, &mut outputs);
    footprint.pinned.sort();
    footprint.pinned.dedup();
    crate::buildflags::rewrite(&mut args, &carried, |i| {
        relative_from(&workspace.cwd, &i.path)
    });

    let project = workspace.into_project(anchor);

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

    let workdir = remote_workdir(&project)?;
    let status = remote.docker(&args, Some(&workdir), Tty::Auto, &[])?;
    if status.success() {
        outputs.keep();
    }

    // A pull problem must never replace Docker's own exit code.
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

    status_code(status)
}

fn bake(resolved: &Resolved) -> Result<ExitCode> {
    let mut args = resolved.argv.clone();
    let workspace = Workspace::locate()?;
    let remote = Remote::to(&workspace.ssh_dest()?)?;
    let ssh = remote.ssh.clone();
    let plan = match crate::bake::resolve(
        &workspace.cwd,
        &args,
        resolved.tail_start,
        &ssh,
        &workspace.remote_workspace_root(),
    )? {
        crate::bake::Resolution::Forward => {
            return status_code(remote.docker(&args, None, Tty::Auto, &[])?);
        }
        crate::bake::Resolution::Answer(answer) => return answer.emit(),
        crate::bake::Resolution::Plan(plan) => plan,
    };
    crate::bake::rewrite_definition_args(&workspace.cwd, &mut args, resolved.tail_start)?;

    let anchor =
        crate::invocation::workspace_anchor(workspace.workspace_id(), workspace.root.clone());
    let mut footprint = Footprint {
        anchor: anchor.clone(),
        entries: Vec::new(),
        server_refs: Vec::new(),
        whole_anchor: false,
        contexts: Vec::new(),
        pinned: Vec::new(),
        model_json: String::new(),
    };

    let mut outside: Vec<String> = Vec::new();
    let mut outputs = Outputs::new();
    let mut add_dir = |fp: &mut Footprint,
                       path: &Path,
                       why: Why,
                       service: &str,
                       writable: bool,
                       known_dir: bool| {
        if !path.starts_with(&anchor) {
            // Not widened: the anchor decides the remote layout.
            outside.push(format!("{} ({service})", path.display()));
            return;
        }
        if fp.entries.iter().any(|e| e.local == *path) {
            return;
        }
        let is_dir = known_dir || path.is_dir();
        fp.entries.push(Entry {
            local: path.to_path_buf(),
            is_dir,
            exists: path.exists(),
            empty: is_dir && std::fs::read_dir(path).is_ok_and(|mut d| d.next().is_none()),
            why,
            service: service.to_string(),
            writable,
        });
        if !is_dir {
            fp.pinned.push(path.to_path_buf());
        }
    };

    for file in &plan.files {
        add_dir(
            &mut footprint,
            file,
            Why::ComposeFile,
            "bake file",
            false,
            false,
        );
    }
    for target in &plan.targets {
        let who = format!("bake {}", target.name);
        if let Some(context) = &target.context {
            add_dir(&mut footprint, context, Why::Build, &who, false, false);
            if context.is_dir() && context.starts_with(&anchor) {
                footprint.contexts.push(BuildContext {
                    root: context.clone(),
                    dockerfile: target.dockerfile.clone(),
                });
                footprint.whole_anchor |= *context == anchor;
            }
        }
        if let Some(dockerfile) = &target.dockerfile {
            add_dir(&mut footprint, dockerfile, Why::Build, &who, false, false);
        }
        for (name, path) in &target.contexts {
            add_dir(
                &mut footprint,
                path,
                Why::Build,
                &format!("{who} ({name})"),
                false,
                false,
            );
        }
        for path in &target.reads {
            add_dir(&mut footprint, path, Why::Build, &who, false, false);
        }
        for write in &target.writes {
            // The plan decides directory shape: a missing local output would otherwise get a file rule.
            if write.path.starts_with(&anchor) {
                outputs.make_room(&write.path, write.is_dir);
            }
            add_dir(
                &mut footprint,
                &write.path,
                Why::Build,
                &who,
                true,
                write.is_dir,
            );
        }
    }
    if let Some(meta) = bake_metadata_file(
        &workspace.cwd,
        &args,
        resolved.tail_start,
        &anchor,
        &mut outputs,
    ) {
        add_dir(
            &mut footprint,
            &meta,
            Why::Build,
            "--metadata-file",
            true,
            false,
        );
    }
    for path in &outside {
        ui::warn(&format!(
            "{path} is outside this workspace, so bake reads it on the server, not here"
        ));
    }
    footprint.contexts.sort_by(|a, b| a.root.cmp(&b.root));
    footprint.contexts.dedup();
    footprint.pinned.sort();
    footprint.pinned.dedup();

    let project = workspace.into_project(anchor);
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

    let workdir = remote_workdir(&project)?;
    let status = remote.docker(&args, Some(&workdir), Tty::Auto, &[])?;
    if status.success() {
        outputs.keep();
    }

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
    status_code(status)
}

fn build_anchor(workspace: &Workspace, input: &BuildInput) -> PathBuf {
    let mut paths = vec![workspace.root.as_path()];
    paths.push(if input.context.is_dir() {
        input.context.as_path()
    } else {
        input.context.parent().unwrap_or(input.context.as_path())
    });
    if let Some((_, _, dockerfile)) = &input.dockerfile {
        paths.push(dockerfile.parent().unwrap_or(dockerfile.as_path()));
    }
    crate::invocation::common_ancestor(&paths)
}

fn reject_compose_globals(globals: &[String], branch: &str) -> Result<()> {
    if globals.is_empty() {
        return Ok(());
    }
    Err(
        fail!("Compose project flags do not apply to `ulak docker {branch}`")
            .now(format!(
                "put Docker's own flags after the command: ulak docker {branch} …"
            ))
            .into_err(),
    )
}

/// Placeholders let rsync see a directory's shape. On drop, files go only while zero bytes and
/// directories only via `remove_dir`, so a real output is never deleted.
struct Outputs {
    made: Vec<Made>,
    keep: bool,
}

enum Made {
    File(PathBuf),
    Dir(PathBuf),
}

impl Outputs {
    fn new() -> Outputs {
        Outputs {
            made: Vec::new(),
            keep: false,
        }
    }

    fn make_room(&mut self, path: &Path, is_dir: bool) {
        // `symlink_metadata`, not `exists`: following a dangling link would write outside the workspace.
        // Whatever is already here is the user's.
        if let Ok(here) = path.symlink_metadata() {
            if here.is_symlink() && !path.exists() {
                ui::warn(&format!(
                    "{} is a symlink to something that is not here, so its output cannot be prepared — it will stay on the server",
                    path.display()
                ));
            }
            return;
        }
        let deepest = if is_dir { Some(path) } else { path.parent() };
        for dir in deepest.map(missing_dirs).unwrap_or_default() {
            if std::fs::create_dir(&dir).is_err() {
                return;
            }
            self.made.push(Made::Dir(dir));
        }
        if !is_dir && std::fs::File::create(path).is_ok() {
            self.made.push(Made::File(path.to_path_buf()));
        }
    }

    fn keep(&mut self) {
        self.keep = true;
    }
}

impl Drop for Outputs {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        // Reverse order: a file before its directory, a child before its parent.
        for made in self.made.iter().rev() {
            match made {
                Made::File(path) => {
                    if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == 0) {
                        let _ = std::fs::remove_file(path);
                    }
                }
                Made::Dir(path) => {
                    let _ = std::fs::remove_dir(path);
                }
            }
        }
    }
}

fn missing_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    let mut at = Some(dir);
    while let Some(path) = at {
        if path.symlink_metadata().is_ok() {
            break;
        }
        missing.push(path.to_path_buf());
        at = path.parent();
    }
    missing.reverse();
    missing
}

/// A missing READ path is not an error: `buildflags` refuses the ones Docker stats, and a missing
/// local cache is a cache miss to Docker.
fn carry_build_inputs(
    carried: &[crate::buildflags::LocalInput],
    footprint: &mut Footprint,
    outputs: &mut Outputs,
) {
    for input in carried {
        let is_dir = input.shape == crate::buildflags::Shape::Dir;
        if input.direction == crate::buildflags::Direction::Write {
            outputs.make_room(&input.path, is_dir);
        }
        footprint.entries.push(Entry {
            local: input.path.clone(),
            is_dir: is_dir || input.path.is_dir(),
            exists: input.path.exists(),
            empty: false,
            why: Why::Build,
            service: format!("docker build {}", input.flag),
            writable: input.direction == crate::buildflags::Direction::Write,
        });
        footprint.pinned.push(input.path.clone());
    }
}

/// Without the placeholder `filter_rules` skips it and the file arrives one bake late.
fn bake_metadata_file(
    cwd: &Path,
    args: &[String],
    tail_start: usize,
    anchor: &Path,
    outputs: &mut Outputs,
) -> Option<PathBuf> {
    let meta = crate::bake::metadata_file(cwd, args, tail_start)?;
    if meta.starts_with(anchor) {
        outputs.make_room(&meta, false);
    }
    Some(meta)
}

fn refuse_local_paths_without_a_context(
    cwd: &Path,
    args: &[String],
    tail_start: usize,
) -> Result<()> {
    let Some(input) = crate::buildflags::scan(cwd, args, tail_start)?
        .into_iter()
        .next()
    else {
        return Ok(());
    };
    let side = if input.direction == crate::buildflags::Direction::Read {
        "the server would read its own"
    } else {
        "the build would write the server's own"
    };
    Err(fail!(
        "{} names {}, and this build's context is not a local directory",
        input.flag,
        input.path.display()
    )
    .now(format!(
        "Ulak carries a build's local files under its context, and a URL, git or stdin context gives it none — so {side}"
    ))
    .now(
        "build from a local context, or run this build on the server itself over ssh — \
         `ulak status` names the host this workspace is bound to",
    )
    .into_err())
}

/// Shared contract: remote minus workspace equals local minus anchor.
pub(crate) fn remote_workdir(project: &Project) -> Result<String> {
    let rel = project.remote_rel(&project.inv.cwd)?;
    Ok(if rel == "." {
        project.remote_dir()
    } else {
        format!("{}/{rel}", project.remote_dir())
    })
}

#[derive(Debug)]
struct BuildInput {
    context_index: usize,
    context: PathBuf,
    dockerfile: Option<(usize, std::ops::Range<usize>, PathBuf)>,
}

impl BuildInput {
    fn parse(cwd: &Path, args: &[String], tail_start: usize) -> Result<Option<BuildInput>> {
        if crate::buildflags::help_wanted(args, tail_start) {
            return Ok(None);
        }
        let positionals = crate::buildflags::positionals(args, tail_start);
        let context_index = match positionals.as_slice() {
            [only] => *only,
            [] => {
                return Err(fail!("docker build needs a context")
                    .now("for example: ulak docker build -t api .")
                    .into_err());
            }
            many => {
                let words: Vec<&str> = many.iter().map(|i| args[*i].as_str()).collect();
                return Err(fail!(
                    "docker build takes one context, and this names {}: {}",
                    many.len(),
                    words.join(" ")
                )
                .now("if one of these is a flag's value, Ulak does not know that flag takes one — report it")
                .into_err());
            }
        };
        let raw_context = &args[context_index];
        if raw_context == "-" || remote_context(raw_context) {
            return Ok(None);
        }
        let context = local_path(cwd, raw_context, "build context")?;

        let mut dockerfile = None;
        if let Some(found) = crate::buildflags::dockerfile(args, tail_start) {
            let Some((index, span)) = found.at else {
                return Err(fail!("{} needs a Dockerfile path", found.flag)
                    .now("for example: ulak docker build -f docker/Dockerfile .")
                    .into_err());
            };
            let raw = &args[index][span.clone()];
            // `-f -` is stdin and an empty `--file=` means the default; neither names a path.
            if !raw.is_empty() && raw != "-" {
                dockerfile = Some((index, span, local_path(cwd, raw, "Dockerfile")?));
            }
        }

        Ok(Some(BuildInput {
            context_index,
            context,
            dockerfile,
        }))
    }

    fn extend_footprint(&self, fp: &mut Footprint) -> Result<()> {
        require_inside(&fp.anchor, &self.context, "build context")?;
        let is_dir = self.context.is_dir();
        push_entry(fp, self.context.clone(), is_dir);
        if is_dir {
            fp.contexts.push(BuildContext {
                root: self.context.clone(),
                dockerfile: self.dockerfile.as_ref().map(|(_, _, p)| p.clone()),
            });
            fp.contexts.sort_by(|a, b| a.root.cmp(&b.root));
            fp.contexts.dedup();
            fp.whole_anchor |= self.context == fp.anchor;
        }

        if let Some((_, _, dockerfile)) = &self.dockerfile {
            require_inside(&fp.anchor, dockerfile, "Dockerfile")?;
            push_entry(fp, dockerfile.clone(), false);
            fp.pinned.push(dockerfile.clone());
            fp.pinned.sort();
            fp.pinned.dedup();
        }
        Ok(())
    }

    fn rewrite_args(&self, cwd: &Path, args: &mut [String]) {
        args[self.context_index] = relative_from(cwd, &self.context);
        if let Some((index, span, dockerfile)) = &self.dockerfile {
            let path = relative_from(cwd, dockerfile);
            args[*index].replace_range(span.clone(), &path);
        }
    }
}

fn push_entry(fp: &mut Footprint, local: PathBuf, is_dir: bool) {
    if fp
        .entries
        .iter()
        .any(|e| e.local == local && e.is_dir == is_dir)
    {
        return;
    }
    let empty = is_dir && std::fs::read_dir(&local).is_ok_and(|mut d| d.next().is_none());
    fp.entries.push(Entry {
        local,
        is_dir,
        exists: true,
        empty,
        why: Why::Build,
        service: "docker build".into(),
        writable: false,
    });
}

fn require_inside(anchor: &Path, path: &Path, label: &str) -> Result<()> {
    if path.starts_with(anchor) {
        return Ok(());
    }
    Err(fail!(
        "the {label} {} sits outside this project's workspace anchor {}",
        path.display(),
        anchor.display()
    )
    .now("move the context under the project, or declare it as a compose build context")
    .into_err())
}

fn local_path(cwd: &Path, raw: &str, label: &str) -> Result<PathBuf> {
    let path = Path::new(raw);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    path.canonicalize()
        .with_context(|| format!("{label} {} cannot be read", path.display()))
}

fn remote_context(raw: &str) -> bool {
    raw.contains("://") || raw.starts_with("git@")
}

pub(crate) fn relative_from(from: &Path, target: &Path) -> String {
    let common = crate::invocation::common_ancestor(&[from, target]);
    let mut out = PathBuf::new();
    if let Ok(up) = from.strip_prefix(&common) {
        for _ in up.components() {
            out.push("..");
        }
    }
    if let Ok(down) = target.strip_prefix(&common) {
        out.push(down);
    }
    if out.as_os_str().is_empty() {
        ".".into()
    } else {
        out.to_string_lossy().into_owned()
    }
}

pub fn status_code(status: std::process::ExitStatus) -> Result<ExitCode> {
    Ok(ExitCode::from(shell_code(status)))
}

/// A signal-killed child reports 128 + signal, as shells do; out-of-range signals fall back to 130.
fn shell_code(status: std::process::ExitStatus) -> u8 {
    use std::os::unix::process::ExitStatusExt as _;
    match status.code() {
        Some(code) => u8::try_from(code).unwrap_or(1),
        None => status.signal().map_or(130, signal_code),
    }
}

pub(crate) fn signal_code(signo: i32) -> u8 {
    u8::try_from(signo)
        .ok()
        .filter(|n| (1..128).contains(n))
        .map_or(130, |n| 128 + n)
}

fn decode_args(argv: Vec<OsString>) -> Result<Vec<String>> {
    argv.into_iter()
        .map(|arg| {
            arg.into_string().map_err(|bad| {
                fail!("argument {:?} is not valid UTF-8", bad)
                    .now("re-run with UTF-8 arguments")
                    .into_err()
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_forwarding_run_owns_its_connection_and_names_every_tunnel_before_the_host() {
        let ids = tempfile::tempdir().unwrap();
        let ssh = Ssh::new_in("box", &Default::default(), false, ids.path()).unwrap();
        let remote = super::Remote { ssh };
        let args: Vec<String> = ["run", "-p", "8080:80", "nginx"].map(String::from).to_vec();
        let forwards = [
            "127.0.0.1:8080:127.0.0.1:8080".to_string(),
            "127.0.0.1:15432:127.0.0.1:5432".to_string(),
        ];
        for (tty, pty) in [(Tty::Never, false), (Tty::Force, true)] {
            let (cmd, _) = remote.spell_forwarding(&args, None, tty, &[], &forwards);
            let argv: Vec<String> = cmd
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let host = argv.iter().position(|a| a == "--").unwrap();
            assert_eq!(argv[host + 1], "box");
            let before = &argv[..host];
            for pair in [
                ["-o", "ControlMaster=no"],
                ["-S", "none"],
                ["-o", "ExitOnForwardFailure=yes"],
                ["-L", "127.0.0.1:8080:127.0.0.1:8080"],
                ["-L", "127.0.0.1:15432:127.0.0.1:5432"],
            ] {
                assert!(before.windows(2).any(|w| w == pair), "{pair:?} in {argv:?}");
            }
            assert_eq!(before.contains(&"-t".to_string()), pty, "{argv:?}");
            assert!(!argv.contains(&"-tt".to_string()), "{argv:?}");
        }
    }

    fn resolved(args: &[&str]) -> Resolved {
        let argv: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        catalog::resolve(&argv).unwrap()
    }

    #[test]
    fn only_the_commands_where_dash_t_means_a_terminal_get_one() {
        for wants in [
            vec!["run", "-it", "alpine", "sh"],
            vec!["run", "--tty", "-i", "alpine", "sh"],
            vec!["exec", "-it", "web", "bash"],
            vec!["container", "exec", "-ti", "web", "bash"],
            vec!["run", "-t", "-d=false", "alpine", "sh"],
            vec!["run", "-itd=false", "alpine", "sh"],
        ] {
            assert!(
                asked_for_a_tty(&resolved(&wants)),
                "{wants:?} explicitly asked Docker for a TTY"
            );
        }

        for does_not in [
            vec!["logs", "-t", "api"],
            vec!["service", "logs", "-t", "api"],
            vec!["logs", "--tail", "50", "api"],
            vec!["exec", "-i", "web", "sh"],
            vec!["ps", "-a"],
            vec!["run", "--rm", "alpine", "true"],
            vec!["stats"],
            vec!["events", "--since", "1h"],
            vec!["attach", "web"],
            vec!["logs", "-f", "api"],
            vec!["run", "-w/tmp/app", "alpine", "pwd"],
            vec!["run", "-eMODE=test", "alpine", "env"],
            vec!["exec", "-uroot", "web", "sh"],
            vec!["run", "-t=false", "alpine", "true"],
            vec!["run", "-it=false", "alpine", "true"],
            vec!["run", "-t=0", "alpine", "true"],
            vec!["run", "-i=true", "alpine", "cat"],
        ] {
            assert!(
                !asked_for_a_tty(&resolved(&does_not)),
                "{does_not:?} did not ask for a TTY"
            );
        }
    }

    #[test]
    fn a_detached_run_asks_for_no_terminal_of_its_own() {
        for detached in [
            vec!["run", "-itd", "alpine"],
            vec!["run", "-dit", "alpine"],
            vec!["run", "-t", "-d", "alpine"],
            vec!["run", "--tty", "--detach", "alpine"],
            vec!["container", "run", "-itd", "alpine"],
            vec!["run", "-t", "--detach=true", "alpine"],
            vec!["run", "--tty=true", "--detach=true", "alpine"],
            vec!["run", "--tty=1", "-d", "alpine"],
            vec!["run", "--tty=false", "alpine"],
            vec!["run", "-t", "--detach=1", "alpine"],
        ] {
            assert!(
                !asked_for_a_tty(&resolved(&detached)),
                "{detached:?} runs in the background and must not hold this terminal"
            );
        }
    }

    #[test]
    fn stdin_is_only_carried_to_a_command_that_reads_it() {
        for reads in [
            vec!["exec", "-i", "web", "sh"],
            vec!["attach", "web"],
            vec!["start", "-i", "web"],
            vec!["login", "-u", "me", "--password-stdin"],
            vec!["system", "dial-stdio"],
            vec!["system", "prune"],
            vec!["buildx", "prune"],
            vec!["volume", "prune"],
            vec!["plugin", "install", "vieux/sshfs"],
            vec!["swarm", "unlock"],
        ] {
            assert!(
                wants_this_terminals_stdin(&resolved(&reads), false),
                "{reads:?} reads stdin, so a pipeline into it must still arrive"
            );
        }

        for does_not in [
            vec!["ps"],
            vec!["logs", "-f", "api"],
            vec!["stats"],
            vec!["events"],
            vec!["inspect", "web"],
            vec!["image", "ls"],
            vec!["swarm", "unlock-key"],
        ] {
            assert!(
                !wants_this_terminals_stdin(&resolved(&does_not), false),
                "{does_not:?} never reads stdin, and ssh would swallow it"
            );
            assert!(
                wants_this_terminals_stdin(&resolved(&does_not), true),
                "{does_not:?} must keep a terminal's stdin"
            );
        }
    }

    #[test]
    fn a_flag_that_opens_a_file_here_never_reaches_the_daemon_arm() {
        for (refused, flag) in [
            (
                vec!["exec", "--env-file", ".env", "web", "sh"],
                "--env-file",
            ),
            (
                vec!["container", "exec", "--env-file=.env", "web", "sh"],
                "--env-file",
            ),
            (vec!["swarm", "ca", "--ca-cert", "./ca.pem"], "--ca-cert"),
            (
                vec!["buildx", "imagetools", "create", "-f", "./desc.json", "img"],
                "-f",
            ),
        ] {
            let argv: Vec<String> = refused.iter().map(|s| s.to_string()).collect();
            let err = catalog::resolve(&argv)
                .expect_err(&format!("{refused:?} names a file on this machine"))
                .to_string();
            assert!(
                err.contains(flag),
                "{refused:?} was refused without naming the flag: {err}"
            );
        }
        for carried in [
            vec!["exec", "-it", "web", "sh"],
            vec!["swarm", "ca", "--rotate"],
        ] {
            let argv: Vec<String> = carried.iter().map(|s| s.to_string()).collect();
            assert!(catalog::resolve(&argv).is_ok(), "{carried:?} is carriable");
        }
    }

    #[test]
    fn build_context_and_file_are_found_and_rewritten() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("app/docker")).unwrap();
        std::fs::write(temp.path().join("app/docker/Devfile"), "FROM scratch\n").unwrap();
        let cwd = temp.path().canonicalize().unwrap();
        let mut args = vec![
            "build".into(),
            "-f".into(),
            "app/docker/Devfile".into(),
            "-t".into(),
            "demo".into(),
            "app".into(),
        ];
        let input = BuildInput::parse(&cwd, &args, 1).unwrap().unwrap();
        assert_eq!(input.context, cwd.join("app"));
        assert_eq!(
            input.dockerfile.as_ref().unwrap().2,
            cwd.join("app/docker/Devfile")
        );
        input.rewrite_args(&cwd, &mut args);
        assert_eq!(args[2], "app/docker/Devfile");
        assert_eq!(args[5], "app");
    }

    #[test]
    fn every_spelling_of_the_dockerfile_flag_is_read_and_respelled() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("repo/ctx")).unwrap();
        std::fs::create_dir_all(temp.path().join("repo/shared")).unwrap();
        std::fs::write(temp.path().join("repo/shared/Dockerfile"), "FROM scratch\n").unwrap();
        let root = temp.path().join("repo").canonicalize().unwrap();
        let cwd = root.join("ctx");

        for spelling in [
            vec!["-f", "../shared/Dockerfile"],
            vec!["-f../shared/Dockerfile"],
            vec!["-f=../shared/Dockerfile"],
            vec!["--file", "../shared/Dockerfile"],
            vec!["--file=../shared/Dockerfile"],
            vec!["-qf../shared/Dockerfile"],
            vec!["-qf", "../shared/Dockerfile"],
        ] {
            let mut args = vec!["build".to_string()];
            args.extend(spelling.iter().map(|s| s.to_string()));
            args.push(".".to_string());
            let input = BuildInput::parse(&cwd, &args, 1)
                .unwrap()
                .unwrap_or_else(|| panic!("{spelling:?} names a context"));
            assert_eq!(
                input.dockerfile.as_ref().map(|(_, _, p)| p.clone()),
                Some(root.join("shared/Dockerfile")),
                "{spelling:?} names a Dockerfile"
            );

            let workspace = Workspace {
                cwd: cwd.clone(),
                root: cwd.clone(),
                name: "ctx".into(),
                config: crate::config::Config::default(),
                workspace_key: crate::config::WorkspaceKey::from_namespace("test-client", &cwd)
                    .unwrap(),
            };
            assert_eq!(build_anchor(&workspace, &input), root, "{spelling:?}");

            let absolute = root.join("shared/Dockerfile");
            let mut spelled: Vec<String> = args
                .iter()
                .map(|a| a.replace("../shared/Dockerfile", &absolute.to_string_lossy()))
                .collect();
            let input = BuildInput::parse(&cwd, &spelled, 1).unwrap().unwrap();
            input.rewrite_args(&cwd, &mut spelled);
            assert_eq!(spelled, args, "{spelling:?} keeps its own spelling");
        }
    }

    #[test]
    fn a_dash_f_inside_another_flags_value_is_not_a_dockerfile() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().canonicalize().unwrap();
        let args = vec![
            "build".to_string(),
            "--label".to_string(),
            "-f".to_string(),
            ".".to_string(),
        ];
        let input = BuildInput::parse(&cwd, &args, 1).unwrap().unwrap();
        assert_eq!(input.context, cwd);
        assert!(input.dockerfile.is_none());
    }

    #[test]
    fn a_help_shaped_flag_value_is_not_a_help_request() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().canonicalize().unwrap();
        for asking in [vec!["--help"], vec!["--help=true"], vec!["-h"], vec!["-qh"]] {
            let mut args = vec!["build".to_string()];
            args.extend(asking.iter().map(|s| s.to_string()));
            args.push(".".to_string());
            assert!(
                BuildInput::parse(&cwd, &args, 1).unwrap().is_none(),
                "{asking:?} asks for help"
            );
        }
        for building in [
            vec!["--build-arg", "--help"],
            vec!["--label", "-h"],
            vec!["--help=false"],
        ] {
            let mut args = vec!["build".to_string()];
            args.extend(building.iter().map(|s| s.to_string()));
            args.push(".".to_string());
            let input = BuildInput::parse(&cwd, &args, 1)
                .unwrap()
                .unwrap_or_else(|| panic!("{building:?} is a build, not a help request"));
            assert_eq!(input.context, cwd);
        }
    }

    #[test]
    fn absolute_paths_become_remote_cwd_relative() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("repo/sub")).unwrap();
        std::fs::create_dir_all(temp.path().join("repo/context")).unwrap();
        let cwd = temp.path().join("repo/sub").canonicalize().unwrap();
        let context = temp.path().join("repo/context").canonicalize().unwrap();
        assert_eq!(relative_from(&cwd, &context), "../context");
    }

    #[test]
    fn a_parent_build_context_widens_a_compose_free_workspace() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("repo/tools")).unwrap();
        let root = temp.path().join("repo").canonicalize().unwrap();
        std::fs::write(root.join("tools/Dockerfile.base"), "FROM scratch\n").unwrap();
        let workspace = Workspace {
            cwd: root.join("tools"),
            root: root.join("tools"),
            name: "tools".into(),
            config: crate::config::Config::default(),
            workspace_key: crate::config::WorkspaceKey::from_namespace(
                "test-client",
                &root.join("tools"),
            )
            .unwrap(),
        };
        let args = vec![
            "build".into(),
            "-f".into(),
            "Dockerfile.base".into(),
            "..".into(),
        ];
        let input = BuildInput::parse(&workspace.cwd, &args, 1)
            .unwrap()
            .unwrap();

        assert_eq!(build_anchor(&workspace, &input), root);
    }

    #[test]
    fn stdin_and_url_contexts_do_not_claim_local_paths() {
        let cwd = std::env::current_dir().unwrap();
        for context in [
            "-",
            "https://example.invalid/repo.git",
            "git@example.invalid:x/y.git",
        ] {
            let args = vec!["build".into(), context.into()];
            assert!(BuildInput::parse(&cwd, &args, 1).unwrap().is_none());
        }
    }

    fn footprint_at(anchor: &Path) -> Footprint {
        Footprint {
            anchor: anchor.to_path_buf(),
            entries: Vec::new(),
            server_refs: Vec::new(),
            whole_anchor: false,
            contexts: Vec::new(),
            pinned: Vec::new(),
            model_json: String::new(),
        }
    }

    #[test]
    fn an_output_that_stays_empty_is_taken_back_however_the_run_ends() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let meta = root.join("build/out/meta.json");
        let dist = root.join("dist");
        {
            let mut outputs = Outputs::new();
            outputs.make_room(&meta, false);
            outputs.make_room(&dist, true);
            assert!(meta.is_file(), "rsync needs the path to exist to carry it");
            assert!(dist.is_dir(), "and needs to see that this one is a tree");
        }
        assert!(
            !meta.exists(),
            "a zero-byte metadata file was left looking like an answer"
        );
        assert!(
            !root.join("build").exists(),
            "the directories made to hold it were left behind"
        );
        assert!(
            !dist.exists(),
            "an empty dist/ was left where plain docker leaves nothing"
        );
    }

    #[test]
    fn an_output_that_was_filled_in_is_never_taken_back() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let meta = root.join("meta.json");
        let dist = root.join("dist");
        {
            let mut outputs = Outputs::new();
            outputs.make_room(&meta, false);
            outputs.make_room(&dist, true);
            std::fs::write(&meta, "{\"image.name\":\"api\"}").unwrap();
            std::fs::write(dist.join("layer.tar"), "x").unwrap();
        }
        assert!(meta.is_file(), "the answer the build produced was deleted");
        assert!(
            dist.join("layer.tar").is_file(),
            "the output the build produced was deleted"
        );

        let empty = root.join("empty.json");
        {
            let mut outputs = Outputs::new();
            outputs.make_room(&empty, false);
            outputs.keep();
        }
        assert!(empty.is_file());
    }

    #[test]
    fn an_output_path_that_is_a_symlink_is_never_written_through() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("elsewhere")).unwrap();
        let target = root.join("elsewhere/meta.json");
        let link = root.join("meta.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        {
            let mut outputs = Outputs::new();
            outputs.make_room(&link, false);
            assert!(
                !target.exists(),
                "the placeholder was created through the link, outside the workspace"
            );
        }
        assert!(
            link.symlink_metadata().is_ok(),
            "the user's symlink was taken back as if Ulak had made it"
        );
    }

    #[test]
    fn a_local_cache_that_is_not_here_is_a_miss_and_not_a_failure() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("ctx")).unwrap();
        let args: Vec<String> = ["build", "--cache-from", "type=local,src=./cold", "ctx"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let carried = crate::buildflags::scan(&root, &args, 1).unwrap();

        let mut fp = footprint_at(&root);
        let mut outputs = Outputs::new();
        carry_build_inputs(&carried, &mut fp, &mut outputs);

        assert_eq!(fp.entries.len(), 1);
        assert!(!fp.entries[0].exists, "a cache that is not here is absent");
        assert!(
            fp.filter_rules().iter().all(|rule| !rule.contains("cold")),
            "a path that is not here must get no rule: {:?}",
            fp.filter_rules()
        );
        assert!(
            !root.join("cold").exists(),
            "a READ path is never created — only outputs are"
        );
    }

    #[test]
    fn a_context_that_is_not_local_still_refuses_a_flag_that_is() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().canonicalize().unwrap();
        std::fs::write(cwd.join(".npmrc"), "//registry/:_authToken=x\n").unwrap();

        for (line, flag) in [
            (
                vec![
                    "build",
                    "--secret",
                    "id=npm,src=./.npmrc",
                    "https://example.invalid/repo.git",
                ],
                "--secret",
            ),
            (
                vec![
                    "build",
                    "--output",
                    "type=local,dest=./dist",
                    "git@example.invalid:x/y.git",
                ],
                "--output",
            ),
            (
                vec!["build", "--metadata-file", "./meta.json", "-"],
                "--metadata-file",
            ),
        ] {
            let argv: Vec<String> = line.iter().map(|s| s.to_string()).collect();
            let err = refuse_local_paths_without_a_context(&cwd, &argv, 1)
                .expect_err(&format!("{line:?} names a path on this machine"))
                .to_string();
            assert!(err.contains(flag), "the refusal must name the flag: {err}");
        }

        for line in [
            vec!["build", "https://example.invalid/repo.git"],
            vec!["build", "-t", "api", "git@example.invalid:x/y.git"],
            vec![
                "build",
                "--cache-from",
                "type=registry,ref=user/app:cache",
                "-",
            ],
            vec!["build", "--secret", "type=env,id=token,src=TOKEN", "-"],
        ] {
            let argv: Vec<String> = line.iter().map(|s| s.to_string()).collect();
            assert!(
                refuse_local_paths_without_a_context(&cwd, &argv, 1).is_ok(),
                "{line:?} names nothing here and must still be forwarded"
            );
        }
        assert!(
            !cwd.join("dist").exists(),
            "a refusal must not leave a directory behind"
        );
    }

    #[test]
    fn a_bake_metadata_file_is_there_before_the_bake_runs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let args: Vec<String> = ["bake", "--metadata-file", "out/meta.json", "app"]
            .iter()
            .map(|s| s.to_string())
            .collect();

        let meta = {
            let mut outputs = Outputs::new();
            let meta = bake_metadata_file(&root, &args, 1, &root, &mut outputs).unwrap();
            assert_eq!(meta, root.join("out/meta.json"));
            assert!(meta.is_file(), "the bake has nowhere to write home to");
            meta
        };
        assert!(!meta.exists(), "an empty metadata file was left behind");

        let mut outputs = Outputs::new();
        let elsewhere =
            bake_metadata_file(&root, &args, 1, &root.join("proj"), &mut outputs).unwrap();
        assert!(!elsewhere.exists());
    }

    #[test]
    fn a_direct_context_compose_never_named_joins_the_footprint() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("direct")).unwrap();
        std::fs::write(root.join("direct/Dockerfile"), "FROM scratch\n").unwrap();
        let args = vec!["build".into(), "direct".into()];
        let input = BuildInput::parse(&root, &args, 1).unwrap().unwrap();
        let mut fp = Footprint {
            anchor: root.clone(),
            entries: Vec::new(),
            server_refs: Vec::new(),
            whole_anchor: false,
            contexts: Vec::new(),
            pinned: Vec::new(),
            model_json: String::new(),
        };

        input.extend_footprint(&mut fp).unwrap();

        assert_eq!(fp.sync_dirs(), vec![root.join("direct")]);
        assert_eq!(fp.contexts[0].root, root.join("direct"));
        assert!(fp.filter_rules().iter().any(|rule| rule == "+ /direct/***"));
    }

    #[test]
    fn dockers_own_code_travels_and_a_signal_becomes_the_shells_number() {
        use std::os::unix::process::ExitStatusExt as _;
        for code in [0, 1, 2, 125, 126, 127, 255] {
            let status = std::process::ExitStatus::from_raw(code << 8);
            assert_eq!(status.code(), Some(code), "the fixture itself is wrong");
            assert_eq!(
                shell_code(status),
                u8::try_from(code).unwrap(),
                "exit {code}"
            );
        }

        for (signo, want) in [(2, 130), (9, 137), (13, 141), (15, 143)] {
            let status = std::process::ExitStatus::from_raw(signo);
            assert_eq!(status.code(), None, "signal {signo} leaves no exit code");
            assert_eq!(shell_code(status), want, "killed by signal {signo}");
        }

        let killed = std::process::Command::new("sh")
            .args(["-c", "kill -PIPE $$"])
            .status()
            .expect("sh");
        assert_eq!(killed.code(), None, "SIGPIPE was ignored in the child");
        assert_eq!(shell_code(killed), 141);
    }
}
