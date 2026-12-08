mod agent;
mod ansi;
mod app;
mod audit;
mod bake;
mod baseline;
mod bridge;
mod buildflags;
mod catalog;
mod cells;
mod cli;
mod commands;
mod compose;
mod composepaths;
mod config;
mod configcmd;
mod detail;
mod dialog;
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
mod inventory;
mod invocation;
mod ledger;
mod link;
mod lockfile;
mod management;
mod manifest;
mod observer;
mod panes;
mod passthrough;
mod peek;
#[cfg(test)]
mod pictures;
mod policy;
mod popup;
mod ports;
mod preview;
mod proc;
mod removal;
mod resolve;
mod rsync;
mod runspec;
mod selection;
mod service;
mod shim;
mod ssh;
mod stack;
mod stream;
mod sync;
mod theme;
mod trace;
mod tui;
mod ui;
mod verbs;
mod view;
mod volume;
mod walk;
mod workspace;

use std::process::ExitCode;

use anyhow::Result;
use clap::Parser;

use crate::cli::{Cli, Command, ServiceCommand, ShimCommand, VolumeCommand};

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

/// Validate `--host`, or refuse it where it would reach nothing, and
/// record it as the top config layer. Not for `init`: there it is only the
/// host to write, exactly like `ulak init <host>`, and selects nothing.
fn host_flag(cli: &Cli) -> Result<Option<String>> {
    let host = cli.host().map_err(|twice| {
        ui::fail!("{twice}")
            .now("give it once, before the command: ulak --host <ssh-host> <command>")
            .into_err()
    })?;
    let Some(host) = host else {
        return Ok(None);
    };
    // The service belongs to the machine and its stacks keep the servers
    // they were declared on; a shim's children are separate processes the
    // flag never reaches. Accepting it there would be a no-op that reads
    // like a choice.
    if let Some(command) = machine_wide_clean(cli) {
        return Err(machine_wide_refusal("--host", &command));
    }
    let elsewhere = match &cli.command {
        Command::Service { .. } => Some("service"),
        Command::Shim { .. } => Some("shim"),
        Command::Completions { .. } => Some("completions"),
        // Its two servers are --from and --to; a third would select nothing.
        Command::Volume { .. } => Some("volume"),
        _ => None,
    };
    if let Some(command) = elsewhere {
        let mut err = ui::fail!("--host does not apply to `ulak {command}`");
        if command == "volume" {
            err = err.now("name both servers on the command: ulak volume copy <volume> --from <ssh-host> --to <ssh-host>");
        }
        if command == "shim" {
            err = err.now(format!(
                "aim a script's docker with the environment instead: env ULAK_HOST={} ulak shim run -- <command>",
                ssh::sh_quote(host)
            ));
        }
        return Err(err
            .now(format!("run it without --host: ulak {command} …"))
            .into_err());
    }
    if matches!(cli.command, Command::Init { .. }) {
        return config::validate_host_flag(host).map(Some);
    }
    config::set_host_flag(host)?;
    Ok(Some(host.to_string()))
}

/// Record `--server-profile`, or refuse it where it would select nothing:
/// the commands `--host` is refused on, and `init`, which writes a host
/// rather than choosing one. Whether the name is defined is the merged
/// layers' question, answered by the first command that reads them.
fn profile_flag(cli: &Cli) -> Result<()> {
    let Some(name) = cli.server_profile.as_deref() else {
        return Ok(());
    };
    let flag = config::PROFILE_FLAG_NAME;
    if let Some(command) = machine_wide_clean(cli) {
        return Err(machine_wide_refusal(flag, &command));
    }
    let elsewhere = match &cli.command {
        Command::Service { .. } => Some("service"),
        Command::Shim { .. } => Some("shim"),
        Command::Completions { .. } => Some("completions"),
        Command::Init { .. } => Some("init"),
        // Its two servers are --from and --to; a profile would select nothing.
        Command::Volume { .. } => Some("volume"),
        _ => None,
    };
    if let Some(command) = elsewhere {
        let mut err = ui::fail!("{flag} does not apply to `ulak {command}`");
        err = match command {
            "volume" => err.now(
                "name both servers on the command: ulak volume copy <volume> --from <ssh-host> --to <ssh-host>",
            ),
            "shim" => err.now(format!(
                "aim a script's docker with the environment instead: env {}={} ulak shim run -- <command>",
                config::PROFILE_ENV,
                ssh::sh_quote(name)
            )),
            "init" => err.now(
                "init writes a host; a profile is chosen per command: ulak init <ssh-host>",
            ),
            _ => err,
        };
        return Err(err
            .now(format!("run it without {flag}: ulak {command} …"))
            .into_err());
    }
    config::set_profile_flag(name);
    Ok(())
}

/// `clean --forget-destination <HOST> --all` and `clean --prune` select
/// across this machine — by the server named on the command, or by a
/// checkout that is gone — so no config layer takes part, and a server
/// chosen for the command would select nothing. The command as typed, minus
/// the flag, when it is one of them.
fn machine_wide_clean(cli: &Cli) -> Option<String> {
    match &cli.command {
        Command::Clean {
            forget_destination: Some(destination),
            all: true,
            yes,
            ..
        } => Some(format!(
            "{}{}",
            management::forget_all_command(destination.trim()).trim_start_matches("ulak "),
            if *yes { " --yes" } else { "" }
        )),
        Command::Clean {
            prune: true, yes, ..
        } => Some(format!("clean --prune{}", if *yes { " --yes" } else { "" })),
        _ => None,
    }
}

fn machine_wide_refusal(flag: &str, command: &str) -> anyhow::Error {
    ui::fail!("{flag} does not apply to `ulak {command}`")
        .now("it selects across this machine, by the server it names or by a checkout that is gone")
        .now(format!("run it without {flag}: ulak {command}"))
        .into_err()
}

fn run(cli: Cli) -> Result<ExitCode> {
    // Compose globals typed before the command feed EVERY command,
    // including ulak's own — otherwise a repo whose files are named
    // compose.dev.yaml has no way in at all.
    let globals = cli.globals();
    // Before anything reads a config layer — `ensure_global` and the agent
    // below included — so every layer read in this process sees it, and a
    // refused value costs no round trip.
    let typed_host = match host_flag(&cli).and_then(|host| profile_flag(&cli).map(|()| host)) {
        Ok(host) => host,
        // doctor --json owes its document even for this refusal.
        Err(e) if matches!(cli.command, Command::Doctor { json: true, .. }) => {
            return doctor::refused(e);
        }
        Err(e) => return Err(e),
    };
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
        Command::Init { host, .. } => {
            // `ulak init me@box` and `ulak [init] --host me@box` write the
            // same line, and neither selects a server for anything else.
            if let (Some(written), Some(typed)) = (host.as_deref(), typed_host.as_deref())
                && written.trim() != typed
            {
                return Err(
                    ui::fail!("init is given two hosts: {written} and --host {typed}")
                        .now(format!("give one: ulak init {}", ssh::sh_quote(typed)))
                        .into_err(),
                );
            }
            init::run(host.or(typed_host), &globals)?;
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
            let resolve = crate::resolve::resolution(&keep_local, &keep_remote, dry_run)?;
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
            all,
            prune,
            yes,
            ..
        } => commands::clean(
            &globals,
            &commands::CleanArgs {
                stack: stack.as_deref(),
                forget: forget_destination.as_deref(),
                all,
                prune,
                yes,
            },
        ),
        Command::Volume { command } => match command {
            VolumeCommand::Copy {
                volume,
                from,
                to,
                to_name,
                force,
                image,
            } => volume::run(
                &volume::Request {
                    volume,
                    from,
                    to,
                    to_name,
                    force,
                    image,
                },
                &globals,
            ),
            VolumeCommand::Docker(argv) => {
                let forwarded = argv
                    .iter()
                    .map(|v| v.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" ");
                Err(ui::fail!("`ulak volume {forwarded}` is not an Ulak command")
                    .now(format!(
                        "Docker's volume commands live below `ulak docker`: ulak docker volume {forwarded}"
                    ))
                    .now("Ulak's own is: ulak volume copy <volume> --from <ssh-host> --to <ssh-host>")
                    .into_err())
            }
        },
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_profile_is_refused_on_volume_copy_with_the_two_servers_named() {
        let cli = Cli::try_parse_from([
            "ulak",
            "--server-profile",
            "gpu",
            "volume",
            "copy",
            "shop_db",
            "--from",
            "old",
            "--to",
            "new",
        ])
        .unwrap();
        let err = profile_flag(&cli).unwrap_err();
        let text = ui::flatten(&err);
        assert!(
            text.contains("--server-profile does not apply to `ulak volume`"),
            "{text}"
        );
        assert!(
            text.contains("ulak volume copy <volume> --from <ssh-host> --to <ssh-host>"),
            "{text}"
        );
        assert!(text.contains("run it without --server-profile"), "{text}");
    }

    /// The machine-wide `clean` forms select by the server they name or by
    /// a checkout that is gone; a `--host` or `--server-profile` beside
    /// them would select nothing, so each is refused before it is recorded,
    /// with the command as typed minus the flag.
    #[test]
    fn host_and_server_profile_are_refused_on_the_machine_wide_clean() {
        let cases = [
            (
                vec!["ulak", "--host", "box", "clean", "--prune"],
                "--host",
                "ulak clean --prune",
            ),
            (
                vec!["ulak", "--host", "box", "clean", "--prune", "--yes"],
                "--host",
                "ulak clean --prune --yes",
            ),
            (
                vec![
                    "ulak",
                    "--server-profile",
                    "gpu",
                    "clean",
                    "--forget-destination",
                    "dead box",
                    "--all",
                ],
                "--server-profile",
                "ulak clean --forget-destination 'dead box' --all",
            ),
        ];
        for (argv, flag, retry) in cases {
            let cli = Cli::try_parse_from(&argv).unwrap();
            let err = if flag == "--host" {
                host_flag(&cli).unwrap_err()
            } else {
                profile_flag(&cli).unwrap_err()
            };
            let text = ui::flatten(&err);
            assert!(text.contains(&format!("{flag} does not apply")), "{text}");
            assert!(
                text.contains(&format!("run it without {flag}: {retry}")),
                "{argv:?}: {text}"
            );
        }
        // The per-checkout forget and a plain clean are not machine-wide.
        for argv in [
            ["ulak", "clean", "--forget-destination", "dead-box"].as_slice(),
            &["ulak", "clean"],
            &["ulak", "clean", "shop"],
        ] {
            let cli = Cli::try_parse_from(argv).unwrap();
            assert_eq!(machine_wide_clean(&cli), None, "{argv:?}");
        }
    }
}
