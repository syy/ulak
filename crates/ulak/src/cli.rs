use std::ffi::OsString;

use clap::{Parser, Subcommand};

/// Ulak — run Docker workloads on your own server while you edit locally.
///
/// Use `ulak init <ssh-host>` to configure a project, then `ulak doctor`
/// to check it. Run Docker commands with `ulak docker <command>`.

#[derive(Parser, Debug)]
#[command(name = "ulak", version, about, max_term_width = 100)]
pub struct Cli {
    /// Compose file, repeatable — exactly like `docker compose -f`
    ///
    /// For Ulak management commands this selects the project model.
    /// Docker Compose globals may instead stay in Docker's own tree:
    /// `ulak docker compose -f compose.dev.yaml up -d`.
    #[arg(short = 'f', long = "file", value_name = "FILE")]
    pub file: Vec<String>,

    /// Compose project name (`docker compose -p`)
    #[arg(short = 'p', long = "project-name", value_name = "NAME")]
    pub project_name: Option<String>,

    /// Enable a compose profile, repeatable
    #[arg(long, value_name = "PROFILE")]
    pub profile: Vec<String>,

    /// Alternate env file, repeatable (`docker compose --env-file`)
    #[arg(long, value_name = "FILE")]
    pub env_file: Vec<String>,

    /// Base directory for relative paths (`docker compose --project-directory`)
    #[arg(long, value_name = "DIR")]
    pub project_directory: Option<String>,

    /// SSH destination for this command, over ULAK_HOST and every config file
    ///
    /// An alias, hostname or user@hostname. Written before the command,
    /// like the Compose globals: `ulak --host dev-box docker ps`. Not a
    /// Compose global, and never Docker's own `--host`.
    #[arg(long, value_name = "HOST")]
    pub host: Option<String>,

    /// Named server profile for this command, over ULAK_PROFILE
    ///
    /// Selects a `[profiles.NAME]` table from ulak.toml, ulak.local.toml
    /// or the global config: its host and server settings apply over the
    /// files, under every ULAK_* variable and `--host`. Not Compose's
    /// `--profile`, which stays a Compose global.
    #[arg(long = "server-profile", value_name = "NAME")]
    pub server_profile: Option<String>,

    #[command(subcommand)]
    pub command: Command,
}

impl Cli {
    /// The `--host` this command was given: before the command, or after
    /// one that takes it too. Both spellings mean one thing, so two
    /// different values are refused rather than one silently winning.
    pub fn host(&self) -> Result<Option<&str>, String> {
        let after = match &self.command {
            Command::Doctor { host, .. } => host.as_deref(),
            Command::Init { host_flag, .. } => host_flag.as_deref(),
            _ => None,
        };
        match (self.host.as_deref(), after) {
            (Some(before), Some(after)) if before != after => {
                Err(format!("--host is given twice, as {before} and as {after}"))
            }
            (before, after) => Ok(before.or(after)),
        }
    }

    /// `--raw` on the command that was typed.
    pub fn raw(&self) -> bool {
        matches!(
            self.command,
            Command::Doctor { raw: true, .. }
                | Command::Sync { raw: true, .. }
                | Command::Status { raw: true, .. }
                | Command::Clean { raw: true, .. }
        )
    }

    /// The compose globals, back in compose's own argv shape, so the one
    /// canonical invocation is built from a single kind of input no
    /// matter which door the user came through.
    pub fn globals(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut push = |flag: &str, value: &str| {
            out.push(flag.to_string());
            out.push(value.to_string());
        };
        for f in &self.file {
            push("-f", f);
        }
        if let Some(p) = &self.project_name {
            push("-p", p);
        }
        for p in &self.profile {
            push("--profile", p);
        }
        for e in &self.env_file {
            push("--env-file", e);
        }
        if let Some(d) = &self.project_directory {
            push("--project-directory", d);
        }
        out
    }
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Create an ulak.toml for this project (optional convenience)
    Init {
        /// SSH destination to write; omit to create a template
        #[arg(value_name = "HOST")]
        host: Option<String>,
        /// The same destination, spelled as the root flag
        #[arg(long = "host", value_name = "HOST", conflicts_with = "host")]
        host_flag: Option<String>,
    },

    /// Preflight checks: local tools, remote server, compose file references
    Doctor {
        /// One declared stack, by its Compose project name
        ///
        /// Asked for in a terminal when several are declared here. Write
        /// NAME@SERVER when two servers have a stack of that name.
        #[arg(value_name = "STACK")]
        stack: Option<String>,
        /// Check this SSH destination, even outside any project
        ///
        /// In a project it is the root `--host`. Outside one, doctor checks
        /// this machine and that server for everything Ulak needs: ssh,
        /// the Docker daemon, Compose v2, rsync, python3 and disk space.
        #[arg(long, value_name = "HOST")]
        host: Option<String>,
        /// Spell suggested commands in full instead of by stack name
        ///
        /// Absolute Compose files, project name and project directory:
        /// longer, but the same from any directory.
        #[arg(long)]
        raw: bool,
        /// Print one JSON object instead of the report
        ///
        /// Every check with its status (pass, warn, fail or skip), the
        /// problems with their fixes, and `ok`. The exit code is the same.
        #[arg(long)]
        json: bool,
    },

    /// Synchronize project files with the server once
    ///
    /// Send local changes and bring back files written by the stack.
    /// Only paths referenced by the Compose model are synchronized.
    Sync {
        /// One declared stack, by its Compose project name
        ///
        /// Asked for in a terminal when several are declared here. Write
        /// NAME@SERVER when two servers have a stack of that name.
        #[arg(value_name = "STACK")]
        stack: Option<String>,
        /// Preview uploads, downloads, remote deletions and conflicts
        ///
        /// Compares contents on both machines without changing synchronized
        /// files or sync state. Resolving the Compose model may upload temporary configuration
        /// files to the server.
        #[arg(long)]
        dry_run: bool,
        /// Allow up to N server-side deletions without asking, or
        /// `unlimited` to lift the guard
        /// (overrides [sync] max_delete from the config)
        #[arg(long, value_name = "N")]
        max_delete: Option<String>,
        /// Resolve a sync conflict by sending this machine's copy of PATH,
        /// repeatable
        ///
        /// PATH is the file as the conflict warning and `ulak status` name
        /// it. Only a file in conflict is accepted.
        #[arg(long, value_name = "PATH")]
        keep_local: Vec<String>,
        /// Resolve a sync conflict by bringing the server's copy of PATH
        /// home, repeatable
        ///
        /// PATH is the file as the conflict warning and `ulak status` name
        /// it. Only a file in conflict, up to 1 MiB, is accepted.
        #[arg(long, value_name = "PATH")]
        keep_remote: Vec<String>,
        /// Spell suggested commands in full instead of by stack name
        ///
        /// Absolute Compose files, project name and project directory:
        /// longer, but the same from any directory.
        #[arg(long)]
        raw: bool,
    },

    /// Manage the local background service for sync and port forwarding
    ///
    /// The service watches files, brings back container-generated files,
    /// and maintains SSH tunnels for running stacks.
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },

    /// Every setting in effect, and which layer won it
    ///
    /// Reports; it does not judge. `doctor` is the one that reaches the
    /// server and decides whether this machine is ready.
    Config {
        /// Print one JSON object instead of the report
        #[arg(long)]
        json: bool,
    },

    /// Show workspace target, compose ps and disk usage in one round-trip
    Status {
        /// One declared stack, by its Compose project name, from anywhere
        ///
        /// Without it: this project; every stack declared here when there
        /// are several; or, outside a project, every stack on this machine.
        /// Write NAME@SERVER when two servers have a stack of that name.
        #[arg(value_name = "STACK")]
        stack: Option<String>,
        /// Spell commands in full instead of by stack name
        ///
        /// Also lists each stack's whole invocation: absolute Compose files,
        /// project name and project directory, the same from any directory.
        #[arg(long)]
        raw: bool,
        /// Print one JSON object instead of the report
        ///
        /// The service, and each stack's state, tunnels, conflicts and
        /// pending deletions. For one stack it also asks the server.
        #[arg(long)]
        json: bool,
    },

    /// Open the dashboard: containers, images, volumes, networks and logs
    ///
    /// A full-screen view of the server's Docker, like Docker Desktop's
    /// window, with the project you are in at the top. Start, stop,
    /// restart, delete, follow logs, open a shell or a forwarded port —
    /// destructive actions always ask first. Press ? inside for every key.
    Ui,

    /// Delete the remote workspace directory (refuses while a stack still uses it)
    #[command(group(clap::ArgGroup::new("machine_wide").args(["all", "prune"])))]
    Clean {
        /// One declared stack, by its Compose project name
        ///
        /// Required when several are declared here: clean never picks one
        /// for you. Write NAME@SERVER when two servers have a stack of that
        /// name.
        #[arg(value_name = "STACK", conflicts_with_all = ["forget_destination", "all", "prune"])]
        stack: Option<String>,
        /// Forget a destroyed server locally, without contacting it
        ///
        /// Named in full, never a bare --force: this retires the stack
        /// declarations this checkout made on THAT server, and typing it
        /// out is the assertion that the server is gone. Files already sent
        /// there are neither deleted nor forgotten.
        #[arg(long, value_name = "SSH_DEST")]
        forget_destination: Option<String>,
        /// With --forget-destination: every checkout on this machine
        ///
        /// Not only this one: other projects and deleted worktrees too, from
        /// any directory. Lists them and asks first. Stacks on other servers
        /// and every sync receipt stay.
        #[arg(long, requires = "forget_destination")]
        all: bool,
        /// Forget stacks whose checkout or Compose file is gone from this machine
        ///
        /// For deleted checkouts and worktrees, from any directory. Lists them
        /// and asks first; contacts no server, and keeps every sync receipt.
        #[arg(long, conflicts_with = "forget_destination")]
        prune: bool,
        /// Answer yes to the question --all and --prune ask, for scripts
        #[arg(long, requires = "machine_wide")]
        yes: bool,
        /// Spell suggested commands in full instead of by stack name
        ///
        /// Absolute Compose files, project name and project directory:
        /// longer, but the same from any directory.
        #[arg(long)]
        raw: bool,
    },

    /// Copy a named Docker volume between servers, for moving a project
    ///
    /// Ulak never moves server-owned data on its own; this is the explicit
    /// command for a stack's named volumes. Use `ulak volume copy --help`.
    Volume {
        #[command(subcommand)]
        command: VolumeCommand,
    },

    // Keep routing in catalog: the old clap variants left 316 of Docker's 327
    // command paths unreachable. catalog::tests pins this count.
    /// Run a supported Docker command on the configured server
    ///
    /// Use `ulak docker --help` to see the supported command tree.
    #[command(disable_help_flag = true)]
    Docker {
        #[arg(value_name = "ARGV", num_args = 0.., trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },

    /// A stand-in `docker` on your PATH, so a project's own scripts reach the server
    ///
    /// Use `ulak shim run -- <command>` for one script, or `ulak shim install`
    /// to make the stand-ins available in your shell.
    Shim {
        #[command(subcommand)]
        command: ShimCommand,
    },

    /// Print shell completions (bash/zsh/fish) to stdout
    ///
    /// e.g.  ulak completions zsh > "${fpath[1]}/_ulak"
    Completions {
        /// Shell to generate for
        shell: clap_complete::Shell,
    },

    /// A root command that belongs below `ulak docker`
    #[command(external_subcommand)]
    Unrecognized(Vec<OsString>),
}

/// Whether a name is an actual first-level command in Docker's tree.
/// Used only on the error path, to point a misplaced command home.
pub fn is_docker_command(name: &str) -> bool {
    crate::catalog::find(&[name]).is_some()
}

/// The clap command used for SHELL COMPLETIONS only.
///
/// `Cli::command()` describes `ulak docker` as one trailing-var-arg
/// bucket, which is right for parsing (Docker's flags are Docker's
/// business) and useless for completion — it would offer nothing after
/// the word `docker`. So the bucket is swapped for a tree built from
/// the catalog, which knows every command path and its description.
pub fn completion_command() -> clap::Command {
    use clap::CommandFactory;

    Cli::command().mut_subcommand("docker", |_| {
        crate::catalog::completion_tree(clap::Command::new("docker").about("Docker's command tree"))
    })
}

#[derive(Subcommand, Debug)]
pub enum VolumeCommand {
    /// Copy one named volume from one server's Docker to another's
    ///
    /// VOLUME is the Docker name: Compose names volume `db` of project
    /// `shop` as `shop_db` (see `ulak docker volume ls`). The contents
    /// travel as a tar between two throwaway helper containers, through
    /// this machine, and are moved into place only after both ends
    /// succeeded, so a failed copy leaves the destination as it was. The
    /// helper image must already be on both servers; it is never pulled.
    ///
    /// A destination that is not empty or that a running container uses,
    /// and a source that a running container uses, each need consent: a
    /// terminal is asked (No by default), `--force` consents for scripts,
    /// and otherwise the copy is refused.
    ///
    /// e.g.  ulak volume copy shop_db --from old-server --to new-server
    Copy {
        /// The volume's Docker name on --from
        #[arg(value_name = "VOLUME")]
        volume: String,
        /// SSH destination to copy from
        #[arg(long, value_name = "SSH_DEST")]
        from: String,
        /// SSH destination to copy to (may equal --from with --to-name)
        #[arg(long, value_name = "SSH_DEST")]
        to: String,
        /// Name of the volume on --to, if not the same as VOLUME
        #[arg(long, value_name = "VOLUME")]
        to_name: Option<String>,
        /// Consent without asking: REPLACE a non-empty destination's
        /// contents (never merge) and copy a volume that is in use
        #[arg(long)]
        force: bool,
        /// Helper image with `sh` and `tar`, already present on both servers
        #[arg(long, value_name = "IMAGE", default_value = crate::volume::DEFAULT_IMAGE)]
        image: String,
    },

    /// Docker's own volume commands, pointed below `ulak docker`
    #[command(external_subcommand)]
    Docker(Vec<OsString>),
}

#[derive(Subcommand, Debug)]
pub enum ShimCommand {
    /// Write the stand-ins and offer to put them on your PATH
    ///
    /// The PATH line goes into one marked block, and only after you say
    /// yes — so this never edits a shell profile from a script. Run it
    /// again after moving the ulak binary; it replaces the block rather
    /// than adding a second one.
    Install,

    /// Remove the stand-ins and the block this added
    ///
    /// Everything outside Ulak's own two fence lines is left exactly
    /// where it was.
    Uninstall,

    /// Say whether the stand-ins exist, whether they are on this PATH,
    /// and which `docker` would run right now
    Status,

    /// Run one command with the stand-ins in front, installing nothing
    ///
    /// e.g.  ulak shim run -- ./scripts/start.sh
    #[command(disable_help_flag = true)]
    Run {
        #[arg(value_name = "ARGV", num_args = 0.., trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ServiceCommand {
    /// Run the service here, in this terminal (Ctrl-C stops it)
    ///
    /// Every workspace you left `up` keeps syncing, keeps its ports on
    /// localhost, and comes back by itself after a suspend. This is the
    /// same thing the installed service does — the manual crank for when
    /// it is off, or for watching what it actually does.
    Run {
        /// Say what is happening, and run even when `[service] auto` is
        /// off — you are asking for it by hand
        #[arg(long)]
        foreground: bool,
    },

    /// Install (or refresh) the background service on this machine
    ///
    /// ulak does this by itself the first time you run it in a
    /// terminal, so you rarely need it. Run it again once the binary has
    /// moved, to point the service at the ulak you are typing; for an
    /// upgrade in place, `ulak service restart` is enough. Nothing
    /// restarts by itself: that would cut somebody's `up` in half.
    Install {
        /// Write the agent but do not start it now (launchd starts it at
        /// your next login; systemd only once the unit is enabled)
        #[arg(long)]
        no_start: bool,
    },

    /// Remove the installed service and its port tunnels
    ///
    /// To prevent automatic installation on the next terminal command,
    /// also set [service] auto = false in the global configuration.
    Uninstall,

    /// Stop the installed service and start it again
    ///
    /// After an upgrade, when it has stopped reporting, or to start its
    /// log over. It runs the binary its agent names; when that is not
    /// this ulak, it says so — `ulak service install` points it here.
    /// Installs nothing: with no service installed, or with
    /// [service] auto = false, it refuses and says what to run instead.
    Restart,

    /// Say whether the service is installed and running, and what it looks after
    ///
    /// Its pid, its agent file and log, the stacks declared on this
    /// machine, and the command to run when it is not doing its job.
    Status {
        /// Print one JSON object instead of the report
        #[arg(long)]
        json: bool,
    },

    /// Print the installed service's log, or follow it
    ///
    /// What the service says while nobody is watching: tunnels it opened,
    /// ports it could not take, files it brought back, the server it
    /// could not reach. Only the installed service writes this log; one
    /// run by hand prints to its own terminal.
    Logs {
        /// Print the last N lines first (0: none — with -f, only what
        /// comes next)
        #[arg(short = 'n', long = "lines", value_name = "N", default_value_t = 50)]
        lines: usize,
        /// Keep printing lines as the service writes them (Ctrl-C stops)
        #[arg(short = 'f', long)]
        follow: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("ulak").chain(args.iter().copied())).unwrap()
    }

    /// The argv `ulak docker` hands to the catalog.
    fn docker_argv(args: &[&str]) -> Vec<String> {
        let Command::Docker { args } = parse(args).command else {
            panic!("expected the docker branch");
        };
        args.iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn globals_before_the_command_are_ours() {
        // The shape a large monorepo actually uses: many compose files,
        // none of them named compose.yaml.
        let cli = parse(&[
            "-f",
            "compose.base.yaml",
            "-f",
            "compose.dev.yaml",
            "-p",
            "demo",
            "docker",
            "compose",
            "up",
            "-d",
        ]);
        assert_eq!(cli.file, vec!["compose.base.yaml", "compose.dev.yaml"]);
        assert_eq!(cli.project_name.as_deref(), Some("demo"));
        assert_eq!(
            cli.globals(),
            vec![
                "-f",
                "compose.base.yaml",
                "-f",
                "compose.dev.yaml",
                "-p",
                "demo"
            ]
        );
        let Command::Docker { args } = cli.command else {
            panic!("expected docker compose");
        };
        assert_eq!(args, vec!["compose", "up", "-d"]);
    }

    #[test]
    fn a_flag_after_the_command_belongs_to_the_command() {
        // `logs -f` is FOLLOW, not a file — the trap that makes wrapping
        // a CLI dangerous. Same rule compose itself uses: globals come
        // first, everything after the command is the command's.
        let cli = parse(&["docker", "compose", "logs", "-f", "web"]);
        assert!(cli.file.is_empty(), "-f after the command is not a file");
        assert!(cli.globals().is_empty());
        let Command::Docker { args } = cli.command else {
            panic!("expected docker compose");
        };
        assert_eq!(args, vec!["compose", "logs", "-f", "web"]);
    }

    #[test]
    fn docker_argv_reaches_the_catalog_untouched() {
        // Nothing between the user and Docker's own parser: clap must
        // not eat `-t`, `-f`, `--filter` or a bare `.`.
        assert_eq!(
            docker_argv(&["docker", "build", "-t", "demo", "."]),
            vec!["build", "-t", "demo", "."]
        );
        assert_eq!(
            docker_argv(&["docker", "network", "create", "shared"]),
            vec!["network", "create", "shared"]
        );
        assert_eq!(
            docker_argv(&["docker", "ps", "-aq", "--filter", "label=project"]),
            vec!["ps", "-aq", "--filter", "label=project"]
        );
        assert_eq!(
            docker_argv(&["docker", "info", "--format", "{{.ServerVersion}}"]),
            vec!["info", "--format", "{{.ServerVersion}}"]
        );
    }

    #[test]
    fn the_commands_the_old_enum_never_had_now_arrive() {
        // Every one of these used to die at clap with "unrecognized
        // subcommand" before reaching any routing decision at all.
        for argv in [
            vec!["docker", "exec", "-it", "web", "sh"],
            vec!["docker", "logs", "-f", "--tail", "50", "api"],
            vec!["docker", "run", "--rm", "-v", ".:/app", "alpine", "ls"],
            vec!["docker", "cp", "./x", "web:/x"],
            vec!["docker", "container", "prune", "-f"],
            vec!["docker", "system", "df", "-v"],
            vec!["docker", "buildx", "history", "inspect", "attachment", "id"],
        ] {
            let got = docker_argv(&argv);
            assert_eq!(
                got,
                argv[1..].iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                "{argv:?} must arrive verbatim"
            );
        }
    }

    #[test]
    fn old_implicit_compose_commands_are_captured_only_for_guidance() {
        let cli = parse(&["up", "-d"]);
        let Command::Unrecognized(args) = cli.command else {
            panic!("the old shape must not become a real command");
        };
        assert_eq!(args, vec!["up", "-d"]);
    }

    #[test]
    fn ulaks_own_commands_take_them_too() {
        // Without this, a repo with non-standard names has no way in:
        // `init` and `doctor` could not find a project at all.
        for cmd in ["init", "doctor", "sync", "status"] {
            let cli = parse(&["-f", "compose.dev.yaml", cmd]);
            assert_eq!(
                cli.globals(),
                vec!["-f", "compose.dev.yaml"],
                "{cmd} must accept compose globals"
            );
        }
    }

    /// A misplaced doc comment once made `config` advertise status while
    /// `status` had no summary at all, hiding the command's actual contract.
    #[test]
    fn status_and_config_keep_their_own_help_summaries() {
        let command = Cli::command();
        let config = command
            .find_subcommand("config")
            .expect("config subcommand");
        let status = command
            .find_subcommand("status")
            .expect("status subcommand");

        assert_eq!(
            config.get_about().map(ToString::to_string).as_deref(),
            Some("Every setting in effect, and which layer won it")
        );
        assert_eq!(
            status.get_about().map(ToString::to_string).as_deref(),
            Some("Show workspace target, compose ps and disk usage in one round-trip")
        );
    }

    /// One declared stack is addressed by name after the command, with the
    /// command's own flags on either side of it.
    #[test]
    fn a_stack_name_follows_the_management_commands() {
        let Command::Status { stack, .. } = parse(&["status", "shop"]).command else {
            panic!("expected status");
        };
        assert_eq!(stack.as_deref(), Some("shop"));
        let Command::Doctor { stack, .. } = parse(&["doctor", "shop@devbox"]).command else {
            panic!("expected doctor");
        };
        assert_eq!(stack.as_deref(), Some("shop@devbox"));
        let Command::Sync { stack, dry_run, .. } = parse(&["sync", "--dry-run", "shop"]).command
        else {
            panic!("expected sync");
        };
        assert_eq!((stack.as_deref(), dry_run), (Some("shop"), true));
        let Command::Clean { stack, .. } = parse(&["clean", "shop"]).command else {
            panic!("expected clean");
        };
        assert_eq!(stack.as_deref(), Some("shop"));
        let Command::Status { stack, .. } = parse(&["status"]).command else {
            panic!("expected status");
        };
        assert_eq!(stack, None);
    }

    /// Each side of a conflict is chosen per file, repeatably, and only on
    /// `sync`; `resolve::resolution` judges the names themselves.
    #[test]
    fn sync_takes_repeatable_keep_local_and_keep_remote_paths() {
        let Command::Sync {
            keep_local,
            keep_remote,
            ..
        } = parse(&[
            "sync",
            "--keep-local",
            "a.rs",
            "--keep-remote=b.rs",
            "--keep-local",
            "src/c.rs",
        ])
        .command
        else {
            panic!("expected sync");
        };
        assert_eq!(keep_local, ["a.rs", "src/c.rs"]);
        assert_eq!(keep_remote, ["b.rs"]);
        let Command::Sync {
            keep_local,
            keep_remote,
            ..
        } = parse(&["sync"]).command
        else {
            panic!("expected sync");
        };
        assert!(keep_local.is_empty() && keep_remote.is_empty());
        assert!(Cli::try_parse_from(["ulak", "sync", "--keep-local"]).is_err());
        assert!(Cli::try_parse_from(["ulak", "status", "--keep-remote", "a.rs"]).is_err());
    }

    /// The full spelling is asked for on the command it changes, and only
    /// there: the default stays short.
    #[test]
    fn raw_is_asked_for_on_each_management_command_and_off_by_default() {
        for argv in [
            ["status", "--raw"].as_slice(),
            &["doctor", "shop", "--raw"],
            &["sync", "--raw", "--dry-run"],
            &["clean", "--raw"],
        ] {
            assert!(parse(argv).raw(), "{argv:?}");
        }
        for argv in [["status"].as_slice(), &["sync", "--dry-run"], &["doctor"]] {
            assert!(!parse(argv).raw(), "{argv:?}");
        }
        assert!(
            Cli::try_parse_from(["ulak", "init", "--raw"]).is_err(),
            "--raw belongs to the commands whose hints it spells"
        );
    }

    /// `-f` after `service logs` is FOLLOW, the way it is after
    /// `docker compose logs` — never the root's compose file — and `-n`
    /// counts lines, 50 unless asked.
    #[test]
    fn service_logs_takes_follow_and_a_line_count_and_restart_takes_nothing() {
        let cli = parse(&["service", "logs", "-f", "-n", "200"]);
        assert!(cli.file.is_empty(), "-f after logs is not a compose file");
        let Command::Service {
            command: ServiceCommand::Logs { lines, follow },
        } = cli.command
        else {
            panic!("expected service logs");
        };
        assert_eq!((lines, follow), (200, true));

        let Command::Service {
            command: ServiceCommand::Logs { lines, follow },
        } = parse(&["service", "logs"]).command
        else {
            panic!("expected service logs");
        };
        assert_eq!((lines, follow), (50, false));

        let Command::Service {
            command: ServiceCommand::Logs { lines, follow },
        } = parse(&["service", "logs", "--lines=0", "--follow"]).command
        else {
            panic!("expected service logs");
        };
        assert_eq!((lines, follow), (0, true));

        for refused in [
            ["ulak", "service", "logs", "-n", "-3"].as_slice(),
            &["ulak", "service", "logs", "--lines", "many"],
            &["ulak", "service", "restart", "--now"],
        ] {
            assert!(Cli::try_parse_from(refused).is_err(), "{refused:?}");
        }
        assert!(matches!(
            parse(&["service", "restart"]).command,
            Command::Service {
                command: ServiceCommand::Restart
            }
        ));
    }

    /// `--forget-destination` selects by server, so a stack name beside it
    /// would be a second, contradicting answer.
    #[test]
    fn clean_takes_a_stack_or_a_destination_to_forget_but_not_both() {
        let refused = Cli::try_parse_from(["ulak", "clean", "shop", "--forget-destination", "old"]);
        assert!(refused.is_err(), "both were accepted");
    }

    /// `--all` widens `--forget-destination` and means nothing alone;
    /// `--prune` selects by absence, so a stack name or a server beside it
    /// would be a second, contradicting answer; `--yes` answers the question
    /// only those two ask, and is refused where it would answer nothing —
    /// above all the protected-data question of a plain `clean`.
    #[test]
    fn clean_takes_all_with_a_destination_and_prune_alone_and_yes_only_with_either() {
        let Command::Clean {
            forget_destination,
            all,
            prune,
            yes,
            stack,
            ..
        } = parse(&[
            "clean",
            "--forget-destination",
            "dead-box",
            "--all",
            "--yes",
        ])
        .command
        else {
            panic!("expected clean");
        };
        assert_eq!(
            (forget_destination.as_deref(), all, prune, yes, stack),
            (Some("dead-box"), true, false, true, None)
        );
        let Command::Clean {
            prune, yes, all, ..
        } = parse(&["clean", "--prune"]).command
        else {
            panic!("expected clean");
        };
        assert_eq!((prune, yes, all), (true, false, false));
        let Command::Clean { prune, yes, .. } = parse(&["clean", "--yes", "--prune"]).command
        else {
            panic!("expected clean");
        };
        assert_eq!((prune, yes), (true, true));
        let Command::Clean { all, yes, .. } =
            parse(&["clean", "--forget-destination", "dead-box"]).command
        else {
            panic!("expected clean");
        };
        assert_eq!(
            (all, yes),
            (false, false),
            "the per-checkout forget is unchanged"
        );
        let Command::Clean {
            prune, all, yes, ..
        } = parse(&["clean"]).command
        else {
            panic!("expected clean");
        };
        assert!(!prune && !all && !yes, "all three are off unless asked");

        for refused in [
            ["ulak", "clean", "--all"].as_slice(),
            &["ulak", "clean", "shop", "--all"],
            &["ulak", "clean", "--prune", "shop"],
            &[
                "ulak",
                "clean",
                "--prune",
                "--forget-destination",
                "dead-box",
            ],
            &["ulak", "clean", "--prune", "--all"],
            &["ulak", "clean", "--yes"],
            &["ulak", "clean", "shop", "--yes"],
            &["ulak", "clean", "--forget-destination", "dead-box", "--yes"],
            &["ulak", "clean", "-y", "--prune"],
            &["ulak", "status", "--prune"],
        ] {
            assert!(Cli::try_parse_from(refused).is_err(), "{refused:?}");
        }
    }

    /// `--host` and `--server-profile` still parse beside the machine-wide
    /// forms — `main` refuses them with a next step, which clap cannot.
    #[test]
    fn host_and_server_profile_parse_beside_the_machine_wide_clean_for_main_to_refuse() {
        let cli = parse(&["--host", "box", "clean", "--prune"]);
        assert_eq!(cli.host(), Ok(Some("box")));
        let cli = parse(&[
            "--server-profile",
            "gpu",
            "clean",
            "--forget-destination",
            "dead-box",
            "--all",
        ]);
        assert_eq!(cli.server_profile.as_deref(), Some("gpu"));
    }

    /// `--json` belongs to the reporting commands, off unless asked.
    #[test]
    fn status_doctor_and_service_status_take_json() {
        let Command::Status { json, stack, .. } = parse(&["status", "--json", "shop"]).command
        else {
            panic!("expected status");
        };
        assert_eq!((json, stack.as_deref()), (true, Some("shop")));
        let Command::Doctor { json, .. } = parse(&["doctor", "--json"]).command else {
            panic!("expected doctor");
        };
        assert!(json);
        let Command::Doctor { json, .. } = parse(&["doctor"]).command else {
            panic!("expected doctor");
        };
        assert!(!json);
        for (argv, want) in [
            (["service", "status"].as_slice(), false),
            (&["service", "status", "--json"], true),
        ] {
            let Command::Service {
                command: ServiceCommand::Status { json },
            } = parse(argv).command
            else {
                panic!("expected service status");
            };
            assert_eq!(json, want, "{argv:?}");
        }
        assert!(Cli::try_parse_from(["ulak", "sync", "--json"]).is_err());
    }

    /// `--host` is ours before the command, never a Compose global, and
    /// `doctor` and `init` take it after themselves too; one value typed
    /// twice is fine, two different ones are refused.
    #[test]
    fn host_is_a_root_flag_and_doctor_and_init_take_it_too() {
        let cli = parse(&["--host", "me@dev-box", "status"]);
        assert_eq!(cli.host(), Ok(Some("me@dev-box")));
        assert!(cli.globals().is_empty(), "--host is not a Compose global");

        let cli = parse(&["-f", "a.yaml", "--host=box", "docker", "ps"]);
        assert_eq!(cli.host(), Ok(Some("box")));
        assert_eq!(cli.globals(), vec!["-f", "a.yaml"]);

        assert_eq!(parse(&["doctor", "--host", "box"]).host(), Ok(Some("box")));
        assert_eq!(
            parse(&["doctor", "--json", "--host", "box"]).host(),
            Ok(Some("box"))
        );
        assert_eq!(
            parse(&["--host", "box", "doctor", "--host", "box"]).host(),
            Ok(Some("box"))
        );
        assert!(
            parse(&["--host", "one", "doctor", "--host", "two"])
                .host()
                .is_err()
        );
        assert_eq!(parse(&["doctor"]).host(), Ok(None));

        // `init <host>` stays positional; `init --host` is the same line.
        let Command::Init { host, host_flag } = parse(&["init", "me@box"]).command else {
            panic!("expected init");
        };
        assert_eq!((host.as_deref(), host_flag), (Some("me@box"), None));
        let cli = parse(&["init", "--host", "me@box"]);
        assert_eq!(cli.host(), Ok(Some("me@box")));
        let Command::Init { host, .. } = cli.command else {
            panic!("expected init");
        };
        assert_eq!(host, None);
        assert!(Cli::try_parse_from(["ulak", "init", "a", "--host", "b"]).is_err());

        // After any other command it is that command's business, not ours.
        assert!(Cli::try_parse_from(["ulak", "status", "--host", "box"]).is_err());
        assert!(Cli::try_parse_from(["ulak", "--host"]).is_err());
        Cli::command().debug_assert();
    }

    /// `--server-profile` is Ulak's, before the command, and never a
    /// Compose global; Compose's own root `--profile` keeps its meaning and
    /// still travels as a global, beside it or alone.
    #[test]
    fn a_server_profile_is_a_root_flag_and_compose_keeps_its_profile() {
        let cli = parse(&["--server-profile", "gpu", "status"]);
        assert_eq!(cli.server_profile.as_deref(), Some("gpu"));
        assert!(
            cli.globals().is_empty(),
            "a server profile is not a Compose global"
        );

        let cli = parse(&[
            "--profile",
            "dev",
            "--server-profile=gpu",
            "--host",
            "box",
            "docker",
            "compose",
            "ps",
        ]);
        assert_eq!(cli.server_profile.as_deref(), Some("gpu"));
        assert_eq!(cli.host(), Ok(Some("box")));
        assert_eq!(cli.globals(), vec!["--profile", "dev"]);

        let cli = parse(&["--profile", "dev", "sync"]);
        assert_eq!(
            cli.server_profile, None,
            "Compose's --profile selects no server"
        );
        assert_eq!(cli.globals(), vec!["--profile", "dev"]);

        // After a command it is that command's business, not ours, and
        // after `ulak docker` Docker's argv is never read for it.
        assert!(Cli::try_parse_from(["ulak", "status", "--server-profile", "gpu"]).is_err());
        assert!(Cli::try_parse_from(["ulak", "--server-profile"]).is_err());
        assert_eq!(
            docker_argv(&["docker", "run", "--server-profile", "x", "img"]),
            vec!["run", "--server-profile", "x", "img"]
        );
    }

    /// Docker has a `--host` of its own; after `ulak docker` it arrives at
    /// the catalog verbatim, never as Ulak's.
    #[test]
    fn dockers_own_host_flag_reaches_the_catalog_untouched() {
        let cli = parse(&["docker", "--host", "tcp://x", "ps"]);
        assert_eq!(cli.host(), Ok(None));
        let Command::Docker { args } = cli.command else {
            panic!("expected docker");
        };
        assert_eq!(args, vec!["--host", "tcp://x", "ps"]);
        assert_eq!(
            docker_argv(&["docker", "run", "--host", "x", "img"]),
            vec!["run", "--host", "x", "img"]
        );
        assert_eq!(
            docker_argv(&["--host", "box", "docker", "compose", "-H", "x", "ps"]),
            vec!["compose", "-H", "x", "ps"]
        );
    }

    /// `volume copy` takes its two servers as flags of its own, its
    /// target name and image optionally, and consent only when asked;
    /// anything else after `volume` is Docker's and is captured only to be
    /// pointed below `ulak docker`.
    #[test]
    fn volume_copy_takes_two_servers_and_leaves_dockers_volume_commands_to_docker() {
        let Command::Volume {
            command:
                VolumeCommand::Copy {
                    volume,
                    from,
                    to,
                    to_name,
                    force,
                    image,
                },
        } = parse(&["volume", "copy", "shop_db", "--from", "old", "--to=new"]).command
        else {
            panic!("expected volume copy");
        };
        assert_eq!(
            (volume.as_str(), from.as_str(), to.as_str()),
            ("shop_db", "old", "new")
        );
        assert_eq!((to_name, force, image.as_str()), (None, false, "busybox"));

        let Command::Volume {
            command:
                VolumeCommand::Copy {
                    to_name,
                    force,
                    image,
                    ..
                },
        } = parse(&[
            "volume",
            "copy",
            "--force",
            "--from",
            "a",
            "--to",
            "a",
            "--to-name",
            "db2",
            "--image",
            "alpine:3.20",
            "db",
        ])
        .command
        else {
            panic!("expected volume copy");
        };
        assert_eq!(
            (to_name.as_deref(), force, image.as_str()),
            (Some("db2"), true, "alpine:3.20")
        );

        for refused in [
            ["ulak", "volume", "copy", "db", "--to", "b"].as_slice(),
            &["ulak", "volume", "copy", "db", "--from", "a"],
            &["ulak", "volume", "copy", "--from", "a", "--to", "b"],
            &[
                "ulak",
                "volume",
                "copy",
                "db",
                "--from",
                "a",
                "--to",
                "b",
                "--force=yes",
            ],
        ] {
            assert!(Cli::try_parse_from(refused).is_err(), "{refused:?}");
        }

        let Command::Volume {
            command: VolumeCommand::Docker(argv),
        } = parse(&["volume", "ls", "-q"]).command
        else {
            panic!("expected Docker's volume ls to be captured");
        };
        assert_eq!(argv, ["ls", "-q"]);
        Cli::command().debug_assert();
    }

    /// The dashboard is no longer labelled beta anywhere in its help.
    #[test]
    fn ui_help_carries_no_beta_label() {
        let mut command = Cli::command();
        let ui = command.find_subcommand_mut("ui").expect("ui subcommand");
        let help = ui.render_long_help().to_string();
        assert!(help.starts_with("Open the dashboard: containers"), "{help}");
        assert!(!help.to_lowercase().contains("beta"), "{help}");
        let root = Cli::command().render_long_help().to_string();
        assert!(!root.to_lowercase().contains("beta"), "{root}");
    }
}
