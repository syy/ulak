mod agent;
mod ansi;
mod app;
mod audit;
mod bake;
mod baseline;
mod bridge;
mod buildflags;
mod catalog;
mod cli;
mod commands;
mod compose;
mod composepaths;
mod config;
mod configcmd;
mod dirfd;
mod docker;
mod dockerignore;
mod doctor;
mod engine;
mod feed;
mod footprint;
mod forward;
mod hashcache;
mod hashid;
mod init;
mod intent;
mod invocation;
mod ledger;
mod link;
mod lockfile;
mod management;
mod manifest;
mod observer;
mod passthrough;
#[cfg(test)]
mod pictures;
mod proc;
mod runspec;
mod selection;
mod service;
mod shim;
mod ssh;
mod stack;
mod stream;
mod sync;
mod tui;
mod ui;
mod verbs;
mod view;
mod walk;

use std::process::ExitCode;

use anyhow::Result;
use clap::Parser;

use crate::cli::{Cli, Command, ServiceCommand, ShimCommand};

fn main() -> ExitCode {
    // `ulak __link` stands in for ssh (`link.rs`) and is addressed like it.
    // Its arguments are ssh's, handed on untouched when it becomes ssh, so
    // clap never reads them, and nothing a command does on the way in
    // (the global config, the agent) runs for it.
    let mut argv = std::env::args_os().skip(1);
    if argv.next().as_deref() == Some(std::ffi::OsStr::new(link::SUBCOMMAND)) {
        return link::run(argv.collect());
    }
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(err) => {
            ui::render_error(&err);
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    // Compose globals typed before the command feed EVERY command,
    // including ulak's own — otherwise a repo whose files are named
    // compose.dev.yaml has no way in at all.
    let globals = cli.globals();
    // ulak is on this machine, so the service is on this machine —
    // not hung off `init` (which an upgrading user never runs again) and
    // not hung off `up -d` (whose job is a stack, not a login item).
    // `service` itself is excluded: the agent must not install itself,
    // and `completions` writes to stdout, which must stay pure.
    if !matches!(
        cli.command,
        Command::Service { .. } | Command::Completions { .. } | Command::Unrecognized(..)
    ) {
        // Before the agent, deliberately: the failure path in
        // `agent::ensure` points the user at the global config for the
        // off switch, and that sentence should name a file that exists.
        init::ensure_global();
        agent::ensure();
    }
    if cli.raw() {
        management::spell_raw();
    }
    match cli.command {
        Command::Init { host } => {
            init::run(host, &globals)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Sync {
            stack,
            dry_run,
            max_delete,
            keep_local,
            keep_remote,
            ..
        } => {
            // Checked before anything connects: a refusal here costs no
            // round trip and changes nothing.
            let resolve = sync::resolution(&keep_local, &keep_remote, dry_run)?;
            let mut command_args = Vec::new();
            if dry_run {
                command_args.push("--dry-run".to_string());
            }
            if let Some(value) = &max_delete {
                command_args.push("--max-delete".to_string());
                command_args.push(value.clone());
            }
            for (flag, paths) in [
                ("--keep-local", &keep_local),
                ("--keep-remote", &keep_remote),
            ] {
                for path in paths {
                    command_args.push(flag.to_string());
                    command_args.push(path.clone());
                }
            }
            let project = management::project(
                &globals,
                "sync",
                &command_args,
                stack.as_deref(),
                management::Choose::Ask,
            )?;
            let b = config::bind_located(project)?;
            let stack_id = intent::stack_id(&b.dest, &b.project.compose_identity());
            if let Some(said) = agent::stack_complaint(&stack_id, "sync") {
                ui::warn(&said);
            }
            ui::info(&format!(
                "{}  →  {}:{}",
                b.project.name,
                b.ssh.dest,
                b.project.remote_dir_shown()
            ));
            // The human waits for the lock; only the service steps
            // aside. Both then run the SAME engine, which is what stops
            // a second one from growing.
            let _lock = (!dry_run)
                .then(|| lockfile::WorkspaceLock::acquire(b.project.workspace_id()))
                .transpose()?;
            // Parsed here rather than by clap so the refusal quotes the
            // value as it was typed, like every other Ulak refusal.
            let budget = max_delete
                .as_deref()
                .map(config::parse_delete_budget)
                .transpose()?;
            sync::reconcile_once(
                &b.project,
                &b.footprint,
                &b.ssh,
                &sync::SyncOptions {
                    dry_run,
                    max_delete_override: budget,
                    quiet: false,
                    over_budget: sync::OverBudget::Ask,
                },
                &resolve,
            )?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Doctor { stack, json, .. } => doctor::run(&globals, stack.as_deref(), json),
        Command::Service { command } => match command {
            ServiceCommand::Run { foreground } => service::run(foreground),
            ServiceCommand::Install { no_start } => agent::install(!no_start),
            ServiceCommand::Uninstall => agent::uninstall(),
            ServiceCommand::Restart => agent::restart(),
            ServiceCommand::Logs { lines, follow } => agent::logs(lines, follow),
            ServiceCommand::Status { json } => agent::status(json),
        },
        Command::Config { json } => configcmd::run(&globals, json),
        Command::Status { stack, json, .. } => commands::status(&globals, stack.as_deref(), json),
        Command::Ui => tui::run(&globals),
        Command::Clean {
            stack,
            forget_destination,
            ..
        } => commands::clean(&globals, stack.as_deref(), forget_destination.as_deref()),
        Command::Docker { args } => docker::dispatch(&globals, args),
        Command::Shim { command } => match command {
            ShimCommand::Install => shim::install(),
            ShimCommand::Uninstall => shim::uninstall(),
            ShimCommand::Status => shim::status(),
            ShimCommand::Run { args } => shim::run(args),
        },
        Command::Completions { shell } => {
            let mut cmd = cli::completion_command();
            clap_complete::generate(shell, &mut cmd, "ulak", &mut std::io::stdout());
            Ok(ExitCode::SUCCESS)
        }
        Command::Unrecognized(argv) => {
            let name = argv
                .first()
                .map(|v| v.to_string_lossy().into_owned())
                .unwrap_or_else(|| "<empty>".into());
            let mut err = ui::fail!("`ulak {name}` is not a root command");
            let forwarded = argv
                .iter()
                .map(|v| v.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ");
            if cli::is_docker_command(&name) {
                err = err.now(format!(
                    "Docker commands live below `ulak docker`: ulak docker {forwarded}"
                ));
            } else if catalog::find(&["compose", &name]).is_some() {
                err = err.now(format!(
                    "Compose lives in Docker's tree: ulak docker compose {forwarded}"
                ));
            } else {
                err = err.now(format!(
                    "Docker commands live below `ulak docker`: ulak docker {name} …"
                ));
            }
            Err(err.into_err())
        }
    }
}
