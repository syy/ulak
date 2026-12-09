//! The service becomes part of the system.
//!
//! Everything before this phase still asked for one command:
//! `ulak service run --foreground`. A local bind mount asks for none,
//! so neither may we — the goal sentence is "close the lid, open it in
//! the morning, keep working, **without typing anything**", and the last
//! word of it is what this module removes.
//!
//! **The switch lives in the FILE, not in the code.** The agent runs
//! `ulak service run` without `--foreground`, and `service::run`'s
//! first five lines exit 0 when `[service] auto = false`. So the plist
//! must say `KeepAlive = {SuccessfulExit: false}` and the unit
//! `Restart=on-failure`: a clean exit means "you were told not to run",
//! and reviving it is the opposite of obeying. A service stopped by a
//! signal therefore never exits 0 (`service::signal_exit`): a `kill` is
//! not that switch. Measured, plain
//! `KeepAlive = true` against launchd's 10-second minimum runtime is
//! ~8 640 spawns a day for a service the user switched off.
//!
//! **The heartbeat answers two questions with one file.** "Is the
//! service running?" and "is it the binary I just used?" are the same
//! lookup, and neither `status.json` (one per Docker stack, written only while
//! things go well) nor the process table (which cannot say which version
//! it is) can answer them. A stale heartbeat beside a live pid is the
//! one thing launchd structurally cannot see: running, and wedged.
//!
//! **A version mismatch is SAID, never acted on.** Restarting the
//! service in the middle of somebody's `up` is worse than the mismatch.
//! The user acts on it, when nothing is mid-flight. Every problem
//! `health` reports still names `ulak service install` — the dashboard's
//! `I` runs exactly the fix a problem names (`verbs::Install`), and
//! install restarts too — while `ulak service restart` is the shorter
//! command for a user who already knows the agent is right.
//!
//! **Restart never installs.** `restart` relaunches the agent that is
//! already on disk and nothing else: with no agent it refuses and names
//! `ulak service install`, the one command that writes a login item, and
//! that line stays where the user typed it. It refuses with
//! `[service] auto = false` too — the agent would start, obey the switch
//! and exit 0, and "restarted" would be a lie — and when the agent names
//! a binary that is gone, which only `install` can repoint. A restart
//! runs the binary the agent NAMES, which after an in-place upgrade is
//! the new one; when that is not the ulak being typed, it says so rather
//! than quietly bringing an old build back. It is done only once the new
//! process has beaten: a hand-run `service run --foreground` holds the
//! service lock, the relaunched agent steps aside for it, and only the
//! heartbeat can tell those two endings apart.
//!
//! **The log is read, never rotated, by `logs`.** The file belongs to
//! launchd or systemd while the service runs (see `LOG_CAP`); `--follow`
//! therefore watches for it being cut short or replaced — `install` and
//! `restart` rotate it aside — and starts the new file from its top.
//!
//! **`status` reports and never acts.** Its next step comes from the
//! same `relaunch` verdict `restart` refuses on, so it never suggests a
//! restart that would refuse.
//!
//! Nothing here is a daemon of ours: `launchctl` and `systemctl` are
//! ordinary subprocesses with visible argv, recorded like every other
//! privileged step ulak takes.

use std::fs::File;
use std::io::{IsTerminal, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::config;
use crate::invocation::{self, write_private};
use crate::proc;
use crate::ui::{self, fail};

pub const LABEL: &str = "dev.ulak";
const UNIT: &str = "ulak.service";

const STALE: u64 = 60;
pub const BEAT_EVERY: std::time::Duration = std::time::Duration::from_secs(15);

const LOG_CAP: u64 = 8 * 1024 * 1024;

const SCHEMA: u32 = 1;

const AUDIT: &str = "service";

const MAC_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
const LINUX_PATH: &str =
    "/home/linuxbrew/.linuxbrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Launchd,
    Systemd,
}

fn kind() -> Result<Kind> {
    if cfg!(target_os = "macos") {
        Ok(Kind::Launchd)
    } else if cfg!(target_os = "linux") {
        Ok(Kind::Systemd)
    } else {
        Err(
            fail!("ulak has no background service for this platform yet")
                .now("run it by hand when you need it: ulak service run --foreground")
                .into_err(),
        )
    }
}

fn unit_path(kind: Kind) -> Result<PathBuf> {
    Ok(match kind {
        Kind::Launchd => launchd_unit_path(LABEL)?,
        Kind::Systemd => {
            let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
                Some(x) => PathBuf::from(x),
                None => config::home_dir()?.join(".config"),
            };
            base.join("systemd/user").join(UNIT)
        }
    })
}

fn launchd_unit_path(label: &str) -> Result<PathBuf> {
    Ok(config::home_dir()?
        .join("Library/LaunchAgents")
        .join(format!("{label}.plist")))
}

fn service_dir() -> Result<PathBuf> {
    let dir = invocation::state_dir_required()?.join("service");
    invocation::private_dir(&dir)?;
    Ok(dir)
}

pub fn log_path() -> Result<PathBuf> {
    Ok(service_dir()?.join("service.log"))
}

fn log_file() -> Result<PathBuf> {
    Ok(invocation::state_dir_required()?.join("service/service.log"))
}

fn beat_path() -> Option<PathBuf> {
    Some(invocation::state_dir()?.join("service/heartbeat.json"))
}

// `KeepAlive` is a dict because exit 0 means `auto = false`. `ProcessType` stays `Standard`:
// Darwin's background policy throttles per I/O operation, children included, slowing rsync ~19x.
fn plist(exe: &Path, log: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{label}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{exe}</string>
		<string>service</string>
		<string>run</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>ProcessType</key>
	<string>Standard</string>
	<key>EnvironmentVariables</key>
	<dict>
		<key>PATH</key>
		<string>{path}</string>
	</dict>
	<key>WorkingDirectory</key>
	<string>/</string>
	<key>StandardOutPath</key>
	<string>/dev/null</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#,
        label = LABEL,
        exe = xml(&exe.to_string_lossy()),
        path = MAC_PATH,
        log = xml(&log.to_string_lossy()),
    )
}

/// The systemd user unit.
///
/// `Restart=on-failure` is the same decision as the plist's dictionary.
/// A service a signal stopped exits `128 + n` (`service::signal_exit`),
/// and systemd has two readers of that number. Measured on systemd 259
/// (Ubuntu 26.04) without the two lines below: `kill` revived the service
/// after `RestartSec`, as wanted, but `systemctl --user stop` left the
/// unit `failed` with `status=143`. `SuccessExitStatus` makes those exits
/// a clean stop, and `RestartForceExitStatus` keeps the revival a clean
/// exit would otherwise lose; a manual stop is never restarted either way.
/// `KillMode=control-group` is the one that matters on the way out: the
/// tunnels are children of this process, and stopping the service while
/// leaving local ports pointing at a server nobody maintains is exactly
/// the orphan class this phase exists to close.
fn systemd_unit(exe: &Path, log: &Path) -> String {
    format!(
        "[Unit]\n\
         Description=ulak — keeps the stacks you left up in sync with your server\n\
         Documentation=https://github.com/syy/ulak\n\
         After=default.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exe} service run\n\
         Restart=on-failure\n\
         SuccessExitStatus=130 143\n\
         RestartForceExitStatus=130 143\n\
         RestartSec=5\n\
         KillMode=control-group\n\
         TimeoutStopSec=5\n\
         Environment=PATH={path}\n\
         StandardOutput=null\n\
         StandardError=append:{log}\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exe = exe.display(),
        path = LINUX_PATH,
        log = log.display(),
    )
}

fn unit_text(kind: Kind, exe: &Path, log: &Path) -> String {
    match kind {
        Kind::Launchd => plist(exe, log),
        Kind::Systemd => systemd_unit(exe, log),
    }
}

// launchd silently runs nothing for a malformed plist.
fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn unit_program(text: &str, kind: Kind) -> Option<PathBuf> {
    match kind {
        Kind::Launchd => {
            let array = text.split("<array>").nth(1)?;
            let first = array.split("<string>").nth(1)?;
            Some(PathBuf::from(first.split("</string>").next()?.trim()))
        }
        Kind::Systemd => {
            let line = text.lines().find_map(|l| l.strip_prefix("ExecStart="))?;
            Some(PathBuf::from(line.split_whitespace().next()?))
        }
    }
}

// macOS: a launchd user agent lacks the terminal's TCC grant, so ~/Desktop, ~/Documents and
// iCloud Drive projects read as EPERM with no prompt.
pub fn install(start: bool) -> Result<ExitCode> {
    let kind = kind()?;
    let path = unit_path(kind)?;
    let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(|e| {
            fail!("cannot find the ulak binary that is running ({e})")
                .now("reinstall ulak, then retry: ulak service install")
                .into_err()
        })?;
    let log = log_path()?;
    rotate_log(&log);

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            fail!("cannot create {} ({e})", parent.display())
                .now("check the permissions on your home directory and retry")
                .into_err()
        })?;
    }
    let text = unit_text(kind, &exe, &log);
    write_private(&path, text.as_bytes()).map_err(|e| {
        fail!("cannot write {} ({e})", path.display())
            .now("check the permissions on that directory and retry")
            .into_err()
    })?;

    ui::ok(&format!("service agent written: {}", path.display()));
    ui::dim(&format!("it runs: {} service run", exe.display()));
    if !config::machine_config().service.auto {
        ui::warn(
            "[service] auto = false, so this agent will start, do nothing and exit — which is exactly what that switch means",
        );
    }

    let mut started_now = true;
    // Whether anything will start the agent later: lingering is only
    // worth a word for a unit systemd actually took.
    let mut at_login = true;
    if start {
        match load(kind, &path, "ulak service install") {
            Ok(()) => {
                ui::ok("the service is running, and it will come back by itself after a reboot")
            }
            Err(refused) => {
                // The unit is written and valid; the system just would
                // not take it right now. Deleting it would make the next
                // command try again and fail again — forever, since this
                // also runs automatically — and leaving it in place means
                // the login after the next reboot picks it up anyway,
                // wherever the system reads it then (`NotLoaded::at_login`).
                started_now = false;
                at_login = refused.at_login;
                ui::render_error(&refused.error);
                ui::warn(not_loaded_note(refused.at_login));
            }
        }
    } else {
        // `--no-start` calls neither `launchctl` nor `systemctl`, so what
        // happens at the next login is whatever the files already say.
        at_login = match kind {
            Kind::Launchd => true,
            Kind::Systemd => enable_link(&path).is_some_and(|l| l.symlink_metadata().is_ok()),
        };
        ui::info(&not_started_note(kind, at_login));
    }
    if kind == Kind::Systemd && at_login {
        // Without it a user unit dies at logout and does not return until
        // the next login — which is most of "survives a reboot" gone.
        ui::dim("so it survives a logout too, run once: loginctl enable-linger $USER");
    }
    ui::dim(&format!("what it says goes to {}", log.display()));
    ui::dim(
        "remove the service: ulak service uninstall (also set [service] auto = false in the global config to keep it off)",
    );
    Ok(if started_now {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Hand the unit to the system — starting it, or replacing the process
/// that runs it. `retry` is the command the user typed, which is the one
/// worth retrying.
///
/// `bootout` first because `bootstrap` refuses a label that is already
/// loaded, and both `install` and `restart` must replace a running
/// service.
fn load(kind: Kind, path: &Path, retry: &str) -> std::result::Result<(), NotLoaded> {
    match kind {
        Kind::Launchd => {
            let target = format!("gui/{}", uid());
            let label = format!("{target}/{LABEL}");
            // `bootstrap` refuses a loaded label, and `bootout` is asynchronous: until the old
            // job is gone, bootstrap fails with `5: Input/output error`.
            run_tool("launchctl", &["bootout", &label]);
            let _ = wait_until_gone(&label);
            let mut out = run_tool(
                "launchctl",
                &["bootstrap", &target, &path.to_string_lossy()],
            );
            if !out.ok {
                std::thread::sleep(std::time::Duration::from_secs(1));
                let _ = wait_until_gone(&label);
                out = run_tool(
                    "launchctl",
                    &["bootstrap", &target, &path.to_string_lossy()],
                );
            }
            if !out.ok {
                return Err(NotLoaded {
                    error: fail!("launchctl refused the agent: {}", out.say)
                        .now(format!("check the file: plutil -lint {}", path.display()))
                        .now(format!("then retry: {retry}"))
                        .into_err(),
                    // launchd reads ~/Library/LaunchAgents at every login.
                    at_login: true,
                });
            }
        }
        Kind::Systemd => {
            run_tool("systemctl", &["--user", "daemon-reload"]);
            // `enable --now` leaves an already-running unit alone, so a
            // re-install after an upgrade kept the OLD binary running.
            // `restart` starts a stopped unit and replaces a running one.
            for (step, enabled) in [("enable", false), ("restart", true)] {
                let out = run_tool("systemctl", &["--user", step, UNIT]);
                if !out.ok {
                    return Err(systemd_refusal(&out.say, enabled, path, retry));
                }
            }
        }
    }
    Ok(())
}

/// A unit the system would not take, and what that leaves behind.
struct NotLoaded {
    error: anyhow::Error,
    /// Whether the system starts the agent at the next login regardless.
    /// launchd loads every plist in LaunchAgents then; systemd starts only
    /// a unit `enable` linked, so a refused `enable` leaves a file that
    /// nothing will ever start.
    at_login: bool,
}

/// Did `systemctl --user` fail because this login has no systemd user
/// session to talk to — a container, a CI job, a shell opened with `su`?
///
/// Measured on systemd 259 (Ubuntu), with neither variable set:
/// `env -u XDG_RUNTIME_DIR -u DBUS_SESSION_BUS_ADDRESS systemctl --user
/// enable x.service` exits 1 saying `Failed to connect to user scope bus
/// via local transport: $DBUS_SESSION_BUS_ADDRESS and $XDG_RUNTIME_DIR not
/// defined`. Other releases were not measured, so the match is the part
/// of that sentence that names the failure and not its transport. A
/// `systemctl` that is not there at all is the same answer.
fn no_user_session(say: &str) -> bool {
    (say.contains("Failed to connect to") && say.contains("bus"))
        || say.starts_with("systemctl could not be run")
}

/// Why systemd did not take the unit, with the step that fits the reason:
/// a unit file is only worth checking when a user session read it.
fn systemd_refusal(say: &str, enabled: bool, path: &Path, retry: &str) -> NotLoaded {
    let error = if no_user_session(say) {
        fail!("this login has no systemd user session to hand the unit to: {say}")
            .now("run the service by hand where you need it: ulak service run --foreground")
            .now(format!("or, from a real login session, retry: {retry}"))
            .into_err()
    } else {
        fail!("systemctl refused the unit: {say}")
            .now(format!(
                "check the file: systemd-analyze --user verify {}",
                path.display()
            ))
            .now(format!("then retry: {retry}"))
            .into_err()
    };
    NotLoaded {
        error,
        at_login: enabled,
    }
}

/// What `install` says once the unit is written and the system would not
/// load it. Apart from the printing, so both endings are pinned on a
/// machine that only ever sees one of them.
fn not_loaded_note(at_login: bool) -> &'static str {
    if at_login {
        "the agent is in place and will start at your next login"
    } else {
        "the unit is written, but systemd did not enable it, so nothing will start it — not now and not at your next login. Until a login session can enable it, run the service by hand: ulak service run --foreground"
    }
}

/// Where `systemctl --user enable` links a unit that says
/// `WantedBy=default.target` (`unit_text`): beside the unit, which is how
/// an earlier install's `enable` is seen without asking systemd.
fn enable_link(unit: &Path) -> Option<PathBuf> {
    Some(unit.parent()?.join("default.target.wants").join(UNIT))
}

/// What `install --no-start` says. It only writes the file, so the
/// promise follows from who reads that file at a login: launchd loads
/// every plist in LaunchAgents, systemd starts a unit only once `enable`
/// has linked it — which a first `--no-start` never did.
fn not_started_note(kind: Kind, at_login: bool) -> String {
    match (kind, at_login) {
        (Kind::Launchd, _) => "not started now — it will start at your next login".into(),
        (Kind::Systemd, true) => {
            "not started now — the unit is already enabled, so it will start at your next login"
                .into()
        }
        (Kind::Systemd, false) => format!(
            "not started now, and not enabled: --no-start only writes the unit, so nothing will start it at your next login either. Enable it without starting it: systemctl --user daemon-reload && systemctl --user enable {UNIT} (or enable and start it now: ulak service install)"
        ),
    }
}

/// How long to let launchd finish letting go of a label. Generous, and
/// it costs nothing in the normal case: the first probe usually already
/// says the job is gone.
const BOOTOUT_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

fn wait_until_gone(label: &str) -> bool {
    let deadline = std::time::Instant::now() + BOOTOUT_GRACE;
    loop {
        let mut cmd = Command::new("launchctl");
        cmd.args(["print", label]);
        let loaded = proc::run_bounded(&mut cmd, None, proc::PROBE)
            .map(|b| b.status.success() && !b.timed_out)
            .unwrap_or(false);
        if !loaded {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

const RESTART_GRACE: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq)]
enum Relaunch {
    Off,
    NotInstalled,
    Vanished(PathBuf),
    Go { elsewhere: Option<PathBuf> },
}

fn relaunch(auto: bool, unit: Option<&str>, kind: Kind, this: Option<&Path>) -> Relaunch {
    if !auto {
        return Relaunch::Off;
    }
    let Some(text) = unit else {
        return Relaunch::NotInstalled;
    };
    match unit_program(text, kind) {
        Some(program) if !program.exists() => Relaunch::Vanished(program),
        Some(program) if this.is_some_and(|this| this != program) => Relaunch::Go {
            elsewhere: Some(program),
        },
        _ => Relaunch::Go { elsewhere: None },
    }
}

#[derive(Debug, PartialEq)]
enum CameBack {
    Fresh { pid: u32, version: String },
    HandRun(u32),
    Silent,
}

fn came_back(beat: Option<&Beat>, since: u64, pid_is_ours: bool) -> CameBack {
    match beat {
        Some(b) if pid_is_ours && b.started_unix >= since => CameBack::Fresh {
            pid: b.pid,
            version: b.version.clone(),
        },
        Some(b) if pid_is_ours => CameBack::HandRun(b.pid),
        _ => CameBack::Silent,
    }
}

pub fn restart() -> Result<ExitCode> {
    let kind = kind()?;
    let path = unit_path(kind)?;
    let unit = std::fs::read_to_string(&path).ok();
    let this = std::env::current_exe().and_then(|p| p.canonicalize()).ok();
    let global = config::global_config_path()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "your global config".into());
    let elsewhere = match relaunch(
        config::machine_config().service.auto,
        unit.as_deref(),
        kind,
        this.as_deref(),
    ) {
        Relaunch::Off => {
            return Err(fail!(
                "[service] auto = false, so the installed service would start and exit at once — there is nothing to restart"
            )
            .now(format!(
                "turn it back on: set [service] auto = true in {global}, then: ulak service restart"
            ))
            .now("or run it by hand in this terminal: ulak service run --foreground")
            .into_err());
        }
        Relaunch::NotInstalled => {
            return Err(fail!(
                "no background service is installed on this machine, so there is nothing to restart"
            )
            .now("install and start it: ulak service install")
            .into_err());
        }
        Relaunch::Vanished(gone) => {
            return Err(fail!(
                "the installed service runs {}, which is not there any more",
                gone.display()
            )
            .now("point it at this ulak and start it: ulak service install")
            .into_err());
        }
        Relaunch::Go { elsewhere } => elsewhere,
    };
    if let Some(program) = &elsewhere {
        ui::info(&format!(
            "the service runs {}, not this ulak — restarting that one",
            program.display()
        ));
        ui::dim("to run this ulak instead: ulak service install");
    }

    let log = log_path()?;
    rotate_log(&log);
    let since = crate::intent::now_unix();
    load(kind, &path, "ulak service restart").map_err(|refused| refused.error)?;

    let deadline = std::time::Instant::now() + RESTART_GRACE;
    let ended = loop {
        let beat = read_beat();
        let ours = beat.as_ref().is_some_and(|b| is_ulak(b.pid));
        let ended = came_back(beat.as_ref(), since, ours);
        if matches!(ended, CameBack::Fresh { .. }) || std::time::Instant::now() >= deadline {
            break ended;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    match ended {
        CameBack::Fresh { pid, version } => {
            ui::ok(&format!("the service restarted (pid {pid}, v{version})"));
            ui::dim("what it says: ulak service logs -f");
            Ok(ExitCode::SUCCESS)
        }
        CameBack::HandRun(pid) => {
            ui::warn(&format!(
                "a ulak service started by hand (pid {pid}) is still in charge, so the installed one stepped aside — stop it with Ctrl-C in its terminal, then: ulak service restart"
            ));
            Ok(ExitCode::FAILURE)
        }
        CameBack::Silent => {
            ui::warn(&format!(
                "the service was restarted but has not reported within {}s — what it says: ulak service logs",
                RESTART_GRACE.as_secs()
            ));
            Ok(ExitCode::FAILURE)
        }
    }
}

const FOLLOW_EVERY: Duration = Duration::from_millis(250);

const TAIL_CHUNK: u64 = 64 * 1024;

pub fn logs(lines: usize, follow: bool) -> Result<ExitCode> {
    let path = log_file()?;
    let file = open_log(&path)?;
    let stop = Arc::new(AtomicBool::new(false));
    if follow {
        for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
            signal_hook::flag::register(signal, Arc::clone(&stop)).map_err(|e| {
                fail!("cannot watch for Ctrl-C ({e})")
                    .now("read the log without following it: ulak service logs")
                    .into_err()
            })?;
        }
        ui::dim(&format!("following {}   (Ctrl-C stops)", path.display()));
    } else {
        ui::dim(&path.display().to_string());
    }
    let mut out = std::io::stdout().lock();
    match logs_in(&path, file, lines, follow.then_some(&*stop), &mut out) {
        Ok(()) => Ok(ExitCode::SUCCESS),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(ExitCode::SUCCESS),
        Err(e) => Err(unreadable_log(&path, &e)),
    }
}

pub fn log_tail(lines: usize) -> Result<Vec<u8>> {
    let path = log_file()?;
    let mut file = open_log(&path)?;
    tail_in(&mut file, lines)
        .map(|(tail, _)| tail)
        .map_err(|e| unreadable_log(&path, &e))
}

fn open_log(path: &Path) -> Result<File> {
    match File::open(path) {
        Ok(file) => Ok(file),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let installed = kind().and_then(unit_path).is_ok_and(|unit| unit.exists());
            Err(no_log(path, installed))
        }
        Err(e) => Err(unreadable_log(path, &e)),
    }
}

fn no_log(path: &Path, installed: bool) -> anyhow::Error {
    let failure = fail!(
        "the background service has not written a log on this machine yet ({} does not exist)",
        path.display()
    );
    if installed {
        failure
            .now("the service is installed but has not run since: ulak service restart")
            .into_err()
    } else {
        failure
            .now(
                "only the installed service writes it — install and start it: ulak service install",
            )
            .into_err()
    }
}

fn unreadable_log(path: &Path, e: &std::io::Error) -> anyhow::Error {
    fail!("cannot read the service log {} ({e})", path.display())
        .now(format!("check its permissions: ls -l {}", path.display()))
        .into_err()
}

fn logs_in(
    path: &Path,
    mut file: File,
    lines: usize,
    stop: Option<&AtomicBool>,
    out: &mut impl Write,
) -> std::io::Result<()> {
    let (tail, end) = tail_in(&mut file, lines)?;
    out.write_all(&tail)?;
    out.flush()?;
    let Some(stop) = stop else { return Ok(()) };
    let mut follow = Follow {
        ino: file.metadata()?.ino(),
        file,
        offset: end,
    };
    while !stop.load(Ordering::Relaxed) {
        follow.poll(path, out)?;
        std::thread::sleep(FOLLOW_EVERY);
    }
    Ok(())
}

fn last_lines(bytes: &[u8], n: usize) -> &[u8] {
    if n == 0 {
        return &[];
    }
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let mut seen = 0;
    for (i, b) in body.iter().enumerate().rev() {
        if *b == b'\n' {
            seen += 1;
            if seen == n {
                return &bytes[i + 1..];
            }
        }
    }
    bytes
}

fn tail_in(file: &mut File, n: usize) -> std::io::Result<(Vec<u8>, u64)> {
    let end = file.metadata()?.len();
    let mut buf: Vec<u8> = Vec::new();
    let mut start = end;
    while n > 0 && start > 0 && buf.iter().filter(|b| **b == b'\n').count() <= n {
        let step = TAIL_CHUNK.min(start);
        start -= step;
        let mut chunk = vec![0; step as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut chunk)?;
        chunk.extend_from_slice(&buf);
        buf = chunk;
    }
    Ok((last_lines(&buf, n).to_vec(), end))
}

struct Follow {
    file: File,
    ino: u64,
    offset: u64,
}

impl Follow {
    fn poll(&mut self, path: &Path, out: &mut impl Write) -> std::io::Result<()> {
        match std::fs::metadata(path) {
            Ok(meta) if meta.ino() != self.ino => {
                self.drain(out)?;
                self.file = File::open(path)?;
                self.ino = meta.ino();
                self.offset = 0;
            }
            Ok(meta) if meta.len() < self.offset => self.offset = 0,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.drain(out)
    }

    fn drain(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        self.file.seek(SeekFrom::Start(self.offset))?;
        let mut buf = Vec::new();
        self.file.read_to_end(&mut buf)?;
        if !buf.is_empty() {
            out.write_all(&buf)?;
            out.flush()?;
            self.offset += buf.len() as u64;
        }
        Ok(())
    }
}

pub fn uninstall() -> Result<ExitCode> {
    let kind = kind()?;
    let path = unit_path(kind)?;
    let mut existed = path.exists();

    match kind {
        Kind::Launchd => {
            let target = format!("gui/{}", uid());
            if path.exists() {
                existed = true;
                let loaded = format!("{target}/{LABEL}");
                run_tool("launchctl", &["bootout", &loaded]);
                let _ = wait_until_gone(&loaded);
                std::fs::remove_file(&path).map_err(|e| {
                    fail!("cannot remove service agent {} ({e})", path.display())
                        .now("check its permissions and retry")
                        .into_err()
                })?;
                ui::ok(&format!("agent removed: {}", path.display()));
            }
        }
        Kind::Systemd if existed => {
            run_tool("systemctl", &["--user", "disable", "--now", UNIT]);
            std::fs::remove_file(&path).map_err(|e| {
                fail!("cannot remove service agent {} ({e})", path.display())
                    .now("check its permissions and retry")
                    .into_err()
            })?;
            ui::ok(&format!("agent removed: {}", path.display()));
        }
        Kind::Systemd => {}
    }
    if !existed {
        ui::info("no service agent was installed on this machine");
    }

    // launchd's five seconds before SIGKILL, plus a second of margin.
    let stopped = wait_gone(std::time::Duration::from_secs(6));
    let swept = crate::forward::sweep_orphans();
    if swept > 0 {
        ui::ok(&format!("closed {swept} port tunnel(s) it had open"));
    }
    if let Some(beat) = read_beat().filter(|_| !stopped) {
        ui::warn(&format!(
            "a ulak service (pid {}) is still running — if you started it by hand, stop it with Ctrl-C in that terminal",
            beat.pid
        ));
    } else if let Some(p) = beat_path() {
        let _ = std::fs::remove_file(p);
    }
    if existed {
        ui::dim(&format!(
            "the next ulak command in a terminal installs it again — to keep it off, put [service] auto = false in {}",
            config::global_config_path()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "your global config".into())
        ));
        ui::dim("or bring it back yourself any time: ulak service install");
    }
    Ok(ExitCode::SUCCESS)
}

fn wait_gone(limit: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + limit;
    loop {
        match read_beat() {
            None => return true,
            Some(beat) if !is_ulak(beat.pid) => return true,
            Some(_) => {}
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

pub fn ensure() {
    // Terminal only: tests, CI and scripts must never reach `launchctl` through ulak.
    if !std::io::stderr().is_terminal() {
        return;
    }
    if !config::machine_config().service.auto {
        return;
    }
    let Ok(kind) = kind() else { return };
    let Ok(path) = unit_path(kind) else { return };

    match std::fs::read_to_string(&path) {
        Ok(text) => {
            if let Some(program) = unit_program(&text, kind)
                && !program.exists()
            {
                ui::warn(&format!(
                    "the background service points at {}, which is not there any more — it has not been running",
                    program.display()
                ));
                ui::dim("point it at this ulak: ulak service install");
            }
        }
        Err(_) => {
            ui::info("setting up the ulak background service on this machine (once)");
            if let Err(e) = install(true) {
                ui::render_error(&e);
                ui::dim(&format!(
                    "ulak works without it; the stacks you leave up just will not be looked after. Silence this with [service] auto = false in {}",
                    config::global_config_path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "your global config".into())
                ));
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Beat {
    pub schema: u32,
    pub pid: u32,
    pub version: String,
    pub exe: String,
    #[serde(default)]
    pub exe_mtime_unix: u64,
    #[serde(default)]
    pub started_unix: u64,
    #[serde(default)]
    pub updated_unix: u64,
}

// Read once at start: after a `cargo install` the file on disk is the new build (macOS keeps
// the path with a new mtime; Linux `/proc/self/exe` gains ` (deleted)`).
pub struct Build {
    exe: String,
    mtime_unix: u64,
}

pub fn own_build() -> Build {
    let exe = std::env::current_exe().unwrap_or_default();
    Build {
        exe: exe.to_string_lossy().into_owned(),
        mtime_unix: mtime_of(&exe),
    }
}

pub fn beat(started_unix: u64, build: &Build) {
    let Some(path) = beat_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = invocation::private_dir(parent);
    }
    let value = Beat {
        schema: SCHEMA,
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        exe: build.exe.clone(),
        exe_mtime_unix: build.mtime_unix,
        started_unix,
        updated_unix: crate::intent::now_unix(),
    };
    if let Ok(json) = serde_json::to_vec_pretty(&value) {
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        if write_private(&tmp, &json).is_ok() && std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

pub fn read_beat() -> Option<Beat> {
    let bytes = std::fs::read(beat_path()?).ok()?;
    let beat: Beat = serde_json::from_slice(&bytes).ok()?;
    (beat.schema <= SCHEMA).then_some(beat)
}

fn mtime_of(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Alive {
    No,
    Wedged,
    Yes,
}

fn liveness(beat: &Beat, now: u64, pid_is_ours: bool) -> Alive {
    if !pid_is_ours {
        return Alive::No;
    }
    if now.saturating_sub(beat.updated_unix) > STALE {
        return Alive::Wedged;
    }
    Alive::Yes
}

// `ps`, not `kill -0`: pids are recycled.
fn is_ulak(pid: u32) -> bool {
    let mut cmd = Command::new("ps");
    cmd.args(["-o", "command=", "-p", &pid.to_string()]);
    proc::run_bounded(&mut cmd, None, proc::PROBE)
        .map(|out| String::from_utf8_lossy(&out.stdout).contains("ulak"))
        .unwrap_or(false)
}

pub struct Health {
    pub line: String,
    pub problem: Option<String>,
    pub running: bool,
    pub installed: bool,
    pub state: &'static str,
    pub pid: Option<u32>,
    pub version: Option<String>,
}

pub fn health() -> Health {
    let auto = config::machine_config().service.auto;
    let Ok(kind) = kind() else {
        return Health {
            line: "not available on this platform".into(),
            problem: None,
            running: false,
            installed: false,
            state: "unavailable",
            pid: None,
            version: None,
        };
    };
    let text = unit_path(kind)
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok());
    let installed = text.is_some();
    let vanished = text
        .as_deref()
        .and_then(|t| unit_program(t, kind))
        .filter(|p| !p.exists());
    let beat = read_beat();
    let alive = beat
        .as_ref()
        .map(|b| liveness(b, crate::intent::now_unix(), is_ulak(b.pid)))
        .unwrap_or(Alive::No);
    let beating = beat.as_ref().filter(|_| alive == Alive::Yes);

    if !auto {
        return Health {
            line: format!(
                "off ([service] auto = false){}",
                if alive == Alive::Yes {
                    ", but one is running by hand"
                } else {
                    ""
                }
            ),
            problem: None,
            running: alive == Alive::Yes,
            installed,
            state: "off",
            pid: beating.map(|b| b.pid),
            version: beating.map(|b| b.version.clone()),
        };
    }
    // A missing agent is a problem only in a terminal, where `ensure` already tried to install.
    let here = std::io::stderr().is_terminal();
    match (installed, alive) {
        (false, Alive::Yes) => Health {
            line: "running by hand (not installed)".into(),
            problem: here.then(|| {
                "nothing will look after your stacks once that terminal closes — now: ulak service install".into()
            }),
            running: true,
            installed,
            state: "running",
            pid: beating.map(|b| b.pid),
            version: beating.map(|b| b.version.clone()),
        },
        (false, _) => Health {
            line: if here {
                "not installed".into()
            } else {
                "not installed (ulak only installs it from a terminal)".into()
            },
            problem: here.then(|| {
                "no background service on this machine: the stacks you leave up are not synced and their ports are not forwarded — now: ulak service install".into()
            }),
            running: false,
            installed,
            state: "not_installed",
            pid: None,
            version: None,
        },
        (true, Alive::No) => match vanished {
            Some(gone) => Health {
                line: format!("installed, but points at {} — gone", gone.display()),
                problem: Some(format!(
                    "the service agent still names {}, which is not there any more, so it has been running nothing — now: ulak service install   (points it at this ulak)",
                    gone.display()
                )),
                running: false,
                installed,
                state: "vanished",
                pid: None,
                version: None,
            },
            None => Health {
                line: "installed, NOT running".into(),
                problem: Some(format!(
                    "the service agent is installed but nothing is running — now: ulak service install   (and read {})",
                    log_path().map(|p| p.display().to_string()).unwrap_or_default()
                )),
                running: false,
                installed,
                state: "stopped",
                pid: None,
                version: None,
            },
        },
        (true, Alive::Wedged) => Health {
            line: format!(
                "installed, running but silent for {}s",
                beat.as_ref()
                    .map(|b| crate::intent::now_unix().saturating_sub(b.updated_unix))
                    .unwrap_or(0)
            ),
            problem: Some(format!(
                "the service process is alive but has stopped reporting — now: ulak service install   (restarts it; then read {})",
                log_path().map(|p| p.display().to_string()).unwrap_or_default()
            )),
            running: false,
            installed,
            state: "wedged",
            pid: None,
            version: None,
        },
        (true, Alive::Yes) => {
            let beat = beat.expect("Alive::Yes needs a heartbeat");
            let mut line = format!("running (pid {}, v{})", beat.pid, beat.version);
            let mut problem = None;
            if let Some(drift) = drift(&beat) {
                line.push_str("  ← older than this ulak");
                problem = Some(drift);
            }
            let size = log_path().map(|p| size_of(&p)).unwrap_or(0);
            if size > LOG_CAP {
                problem.get_or_insert_with(|| {
                    format!(
                        "the service log has grown to {} MB — now: ulak service install   (rotates it and restarts)",
                        size / (1024 * 1024)
                    )
                });
            }
            Health {
                pid: Some(beat.pid),
                version: Some(beat.version),
                line,
                problem,
                running: true,
                installed,
                state: "running",
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct StackCount {
    pub live: usize,
    pub idle: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub state: &'static str,
    pub installed: bool,
    pub running: bool,
    pub auto: bool,
    pub pid: Option<u32>,
    pub version: Option<String>,
    pub summary: String,
    pub problem: Option<String>,
    pub next: Option<String>,
    pub agent: Option<String>,
    pub log: Option<String>,
    pub log_exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stacks: Option<StackCount>,
}

pub fn report(stacks: Option<StackCount>) -> Report {
    let health = health();
    let auto = config::machine_config().service.auto;
    let kind = kind().ok();
    let unit = kind.and_then(|k| unit_path(k).ok());
    let text = unit.as_ref().and_then(|p| std::fs::read_to_string(p).ok());
    let this = std::env::current_exe().and_then(|p| p.canonicalize()).ok();
    let verdict = kind.map(|kind| relaunch(auto, text.as_deref(), kind, this.as_deref()));
    let next = next_step(verdict.as_ref(), health.running, health.problem.is_some());
    let log = log_file().ok();
    Report {
        state: health.state,
        installed: health.installed,
        running: health.running,
        auto,
        pid: health.pid,
        version: health.version,
        summary: health.line,
        problem: health
            .problem
            .map(|p| p.split(" — now: ").next().unwrap_or_default().to_string()),
        next: next.map(str::to_string),
        agent: unit
            .filter(|_| health.installed)
            .map(|p| p.display().to_string()),
        log_exists: log.as_ref().is_some_and(|p| p.exists()),
        log: log.map(|p| p.display().to_string()),
        stacks,
    }
}

fn next_step(relaunch: Option<&Relaunch>, running: bool, problem: bool) -> Option<&'static str> {
    let Some(relaunch) = relaunch else {
        return (!running).then_some("ulak service run --foreground");
    };
    match relaunch {
        Relaunch::Off => (!running).then_some("ulak service run --foreground"),
        Relaunch::NotInstalled | Relaunch::Vanished(_) => Some("ulak service install"),
        Relaunch::Go { .. } if running => problem.then_some("ulak service install"),
        Relaunch::Go { .. } => Some("ulak service restart"),
    }
}

fn report_lines(r: &Report, s: &ui::Style) -> Vec<String> {
    let mut lines = vec![format!("{}service{}   {}", s.bold, s.off, r.summary)];
    lines.push(match &r.agent {
        Some(agent) => format!("{}agent{}     {agent}", s.bold, s.off),
        None => format!("{}agent{}     not installed", s.bold, s.off),
    });
    if let Some(log) = &r.log {
        let note = if r.log_exists {
            String::new()
        } else {
            format!("   {}(not written yet){}", s.dim, s.off)
        };
        lines.push(format!("{}log{}       {log}{note}", s.bold, s.off));
    }
    if let Some(n) = r.stacks {
        lines.push(format!(
            "{}stacks{}    {} live · {} idle",
            s.bold, s.off, n.live, n.idle
        ));
    }
    if !r.auto {
        lines.push(format!(
            "{}switched off by [service] auto = false in the global configuration{}",
            s.dim, s.off
        ));
    }
    if let Some(next) = &r.next {
        lines.push(format!("{}now{}       {next}", s.bold, s.off));
    }
    lines
}

pub fn status(json: bool) -> Result<ExitCode> {
    let catalog = crate::intent::catalog();
    let live = catalog.iter().filter(|(_, d)| d.live).count();
    let r = report(Some(StackCount {
        live,
        idle: catalog.len() - live,
    }));
    if json {
        ui::print_json(&r)?;
        return Ok(ExitCode::SUCCESS);
    }
    for line in report_lines(&r, &ui::style_stdout()) {
        println!("{line}");
    }
    if let Some(problem) = &r.problem {
        ui::warn(problem);
    }
    Ok(ExitCode::SUCCESS)
}

const STARTERS: &[&str] = &["up", "start", "restart", "create"];

/// The one sentence about a dead service, in one place: two call paths
/// say it (`stack_complaint` before a command, `stack_complaint_after`
/// once a declaration held), and two copies would drift the way
/// `service::STACK_DOWN`'s doc already paid to learn.
const NO_SERVICE: &str = "you left this stack up, but no ulak service is running — nothing is syncing and no ports are forwarded.";

/// `NO_SERVICE` with the step that fits who is reading it.
///
/// `ensure` installs only from a terminal, so an agent, a CI job or a
/// script with no agent on disk was being sent to the one command this
/// product declines to run for it — on every compose command. Its step is
/// the hand-run service, or the switch that says none is wanted. Where an
/// agent is already written, `install` restarts it whoever is asking —
/// but a unit on disk is also what an `install` systemd refused leaves
/// behind (`not_loaded_note`), so without a terminal that step never
/// stands alone: the hand-run service is named beside it.
///
/// Pure, with both facts handed in, for the reason `service_word` is.
fn no_service_note(terminal: bool, installed: bool) -> String {
    match (terminal, installed) {
        (true, _) => format!("{NO_SERVICE} Start it: ulak service install"),
        (false, true) => format!(
            "{NO_SERVICE} Start it: ulak service install   (or, where no login session can start it, run it yourself: ulak service run --foreground)"
        ),
        (false, false) => format!(
            "{NO_SERVICE} Ulak installs one only from a terminal, so run it yourself: ulak service run --foreground   (or say none is wanted: ULAK_SERVICE_AUTO=false)"
        ),
    }
}

fn no_service() -> String {
    let installed = kind().and_then(unit_path).is_ok_and(|unit| unit.exists());
    no_service_note(std::io::stderr().is_terminal(), installed)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ServiceWord {
    Off,
    Silent,
    Beating,
}

fn service_word(auto: bool, beat: Option<&Beat>, now: u64) -> ServiceWord {
    if !auto {
        return ServiceWord::Off;
    }
    let beating = beat.is_some_and(|b| now.saturating_sub(b.updated_unix) <= STALE);
    if beating {
        ServiceWord::Beating
    } else {
        ServiceWord::Silent
    }
}

fn machine_service_word() -> ServiceWord {
    service_word(
        config::machine_config().service.auto,
        read_beat().as_ref(),
        crate::intent::now_unix(),
    )
}

pub fn stack_complaint(stack_id: &str, doing: &str) -> Option<String> {
    if !crate::intent::read_desired(stack_id)?.live {
        return None;
    }
    match machine_service_word() {
        ServiceWord::Off => return None,
        ServiceWord::Silent => return Some(no_service()),
        ServiceWord::Beating => {}
    }

    let status = crate::intent::read_status(stack_id)?;
    if status.connection != "up" {
        let since = crate::intent::now_unix().saturating_sub(status.since_unix);
        return Some(format!(
            "the service has not been able to reach the server for {} — your saves are not going anywhere. What it says: {}",
            span(since),
            log_path()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        ));
    }
    let note = status.note?;
    if already_answering(doing, &note) {
        return None;
    }
    Some(note)
}

pub fn stack_complaint_after(stack_id: &str) -> Option<String> {
    if !crate::intent::read_desired(stack_id)?.live {
        return None;
    }
    (machine_service_word() == ServiceWord::Silent).then(no_service)
}

fn already_answering(doing: &str, note: &str) -> bool {
    STARTERS.contains(&doing) && note.starts_with(crate::service::STACK_DOWN)
}

fn span(secs: u64) -> String {
    match secs {
        s if s < 90 => format!("{s}s"),
        s if s < 5400 => format!("{}m", s / 60),
        s => format!("{}h", s / 3600),
    }
}

fn drift(beat: &Beat) -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let mine = env!("CARGO_PKG_VERSION");
    if beat.version != mine {
        return Some(format!(
            "the running service is v{} and this ulak is v{mine} — nothing restarts by itself (that would cut somebody's `up` in half). When nothing is mid-flight: ulak service install",
            beat.version
        ));
    }
    if beat.exe == exe.to_string_lossy() && beat.exe_mtime_unix != mtime_of(&exe) {
        return Some(format!(
            "the service is running an older build of {} — nothing restarts by itself. When nothing is mid-flight: ulak service install",
            exe.display()
        ));
    }
    None
}

fn size_of(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

// Only before the system opens the log: while the service runs, launchd or systemd owns the fd.
fn rotate_log(log: &Path) {
    if size_of(log) <= LOG_CAP {
        return;
    }
    let old = log.with_extension("log.1");
    if std::fs::rename(log, &old).is_ok() {
        ui::dim(&format!(
            "the previous service log had grown past {} MB — kept as {}",
            LOG_CAP / (1024 * 1024),
            old.display()
        ));
    }
}

struct Ran {
    ok: bool,
    say: String,
}

fn run_tool(program: &str, args: &[&str]) -> Ran {
    let mut cmd = Command::new(program);
    cmd.args(args);
    let out = proc::run_bounded(&mut cmd, None, proc::PROBE);
    let code = out.as_ref().ok().and_then(|b| b.status.code());
    crate::audit::record_command_in(AUDIT, "system", &cmd, code);
    match out {
        Ok(b) => Ran {
            ok: b.status.success() && !b.timed_out,
            say: String::from_utf8_lossy(&b.stderr).trim().to_string(),
        },
        Err(e) => Ran {
            ok: false,
            say: format!("{program} could not be run ({e})"),
        },
    }
}

fn uid() -> String {
    let mut cmd = Command::new("id");
    cmd.arg("-u");
    proc::run_bounded(&mut cmd, None, proc::PROBE)
        .ok()
        .map(|b| String::from_utf8_lossy(&b.stdout).trim().to_string())
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
        .unwrap_or_else(|| "501".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(kind: Kind) -> String {
        unit_text(
            kind,
            Path::new("/Users/x/.cargo/bin/ulak"),
            Path::new("/Users/x/.local/state/ulak/service/service.log"),
        )
    }

    #[test]
    fn the_agent_runs_the_service_without_foreground() {
        for kind in [Kind::Launchd, Kind::Systemd] {
            let text = sample(kind);
            assert!(text.contains("service"), "{text}");
            assert!(
                !text.contains("--foreground"),
                "the installed unit must never pass --foreground:\n{text}"
            );
        }
    }

    #[test]
    fn a_clean_exit_is_never_revived() {
        let text = sample(Kind::Launchd);
        assert!(
            text.contains(
                "<key>KeepAlive</key>\n\t<dict>\n\t\t<key>SuccessfulExit</key>\n\t\t<false/>"
            ),
            "KeepAlive must be the dictionary, not <true/>:\n{text}"
        );
        assert!(!text.contains("<key>KeepAlive</key>\n\t<true/>"));
        assert!(text.contains("<key>RunAtLoad</key>\n\t<true/>"), "{text}");

        let unit = sample(Kind::Systemd);
        assert!(
            unit.contains("Restart=on-failure"),
            "Restart=always would revive a service told not to run:\n{unit}"
        );
        assert!(!unit.contains("Restart=always"));
        // A signal's exit is a clean stop to `systemctl stop` and still a
        // revival to a `kill`; both lines name the same two exits.
        for line in [
            "SuccessExitStatus=130 143",
            "RestartForceExitStatus=130 143",
        ] {
            assert!(unit.contains(line), "{unit}");
        }
    }

    #[test]
    fn the_agent_is_never_shipped_at_background_io_priority() {
        let text = sample(Kind::Launchd);
        assert!(
            !text.contains("<string>Background</string>"),
            "an agent at background I/O priority is ~20x slower at exactly ulak's workload:\n{text}"
        );
        assert!(
            text.contains("<key>ProcessType</key>\n\t<string>Standard</string>"),
            "{text}"
        );
        let unit = sample(Kind::Systemd);
        assert!(!unit.contains("IOSchedulingClass"), "{unit}");
        assert!(!unit.contains("Nice="), "{unit}");
    }

    #[test]
    fn the_unit_takes_the_tunnels_with_it_and_does_not_wait_forever() {
        let unit = sample(Kind::Systemd);
        assert!(unit.contains("KillMode=control-group"), "{unit}");
        assert!(unit.contains("TimeoutStopSec=5"), "{unit}");
        assert!(unit.contains("WantedBy=default.target"), "{unit}");
    }

    #[test]
    fn both_units_name_a_path_and_a_log() {
        for kind in [Kind::Launchd, Kind::Systemd] {
            let text = sample(kind);
            assert!(text.contains("/Users/x/.cargo/bin/ulak"), "{text}");
            assert!(text.contains("service/service.log"), "{text}");
            assert!(
                text.contains("/usr/bin"),
                "an explicit PATH is hygiene:\n{text}"
            );
        }
    }

    #[test]
    fn a_path_that_needs_escaping_stays_a_valid_plist() {
        let text = plist(Path::new("/Users/A & B/ulak"), Path::new("/tmp/l<og"));
        assert!(text.contains("/Users/A &amp; B/ulak"), "{text}");
        assert!(text.contains("/tmp/l&lt;og"), "{text}");
        assert!(!text.contains("A & B/ulak"));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn the_plist_is_a_plist_launchd_can_parse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.plist");
        std::fs::write(
            &path,
            plist(Path::new("/Users/A & B/ulak"), Path::new("/tmp/l.log")),
        )
        .unwrap();
        let out = Command::new("plutil").arg("-lint").arg(&path).output();
        let Ok(out) = out else {
            return;
        };
        assert!(
            out.status.success(),
            "plutil rejected the agent: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn the_program_can_be_read_back_out_of_both_units() {
        for kind in [Kind::Launchd, Kind::Systemd] {
            assert_eq!(
                unit_program(&sample(kind), kind),
                Some(PathBuf::from("/Users/x/.cargo/bin/ulak")),
                "{kind:?}"
            );
        }
        assert_eq!(unit_program("nothing useful", Kind::Systemd), None);
        assert_eq!(unit_program("<plist></plist>", Kind::Launchd), None);
    }

    fn a_beat() -> Beat {
        Beat {
            schema: SCHEMA,
            pid: 4242,
            version: env!("CARGO_PKG_VERSION").to_string(),
            exe: "/opt/ulak".into(),
            exe_mtime_unix: 100,
            started_unix: 1000,
            updated_unix: 1000,
        }
    }

    #[test]
    fn a_live_pid_that_stopped_writing_is_the_state_launchd_cannot_see() {
        let beat = a_beat();
        assert_eq!(liveness(&beat, 1005, true), Alive::Yes);
        assert_eq!(liveness(&beat, 1000 + STALE + 1, true), Alive::Wedged);
        assert_eq!(liveness(&beat, 1005, false), Alive::No);
    }

    #[test]
    fn the_beat_keeps_the_build_the_service_started_from() {
        let mut started_from = own_build();
        started_from.mtime_unix = 100;
        beat(1000, &started_from);
        let written = read_beat().expect("the beat was just written");
        assert_eq!(written.exe_mtime_unix, 100);
        assert_eq!(written.started_unix, 1000);
        assert_eq!(written.exe, started_from.exe);
        assert!(
            drift(&written).is_some(),
            "a service started from an older build of this exe must be named"
        );
    }

    #[test]
    fn a_service_from_another_build_is_named_but_never_restarted() {
        let mut beat = a_beat();
        beat.version = "0.0.1-old".into();
        let said = drift(&beat).expect("an older service must be reported");
        assert!(said.contains("0.0.1-old"), "{said}");
        assert!(
            said.contains("ulak service install"),
            "the user needs the command that fixes it: {said}"
        );
        let mut other = a_beat();
        other.exe = "/somewhere/else/ulak".into();
        assert!(drift(&other).is_none());
    }

    #[test]
    fn the_no_service_sentence_keys_on_the_heartbeat_and_the_switch_alone() {
        let beat = a_beat();
        assert_eq!(
            service_word(true, Some(&beat), 1000 + STALE),
            ServiceWord::Beating
        );
        assert_eq!(
            service_word(true, Some(&beat), 1000 + STALE + 1),
            ServiceWord::Silent,
            "a stale heartbeat is a dead service, not a busy one"
        );
        assert_eq!(
            service_word(true, None, 1000),
            ServiceWord::Silent,
            "a machine that never started a service looks exactly like this"
        );
        assert_eq!(
            service_word(false, None, 1000),
            ServiceWord::Off,
            "auto = false is silence on purpose, never a complaint"
        );
    }

    #[test]
    fn the_one_complaint_a_starting_stack_must_not_hear() {
        let note = format!(
            "{} my-server — nothing is synced or tunneled until: ulak docker compose up -d",
            crate::service::STACK_DOWN
        );
        // Spelled out, not looped over `STARTERS`, so dropping an entry fails the test.
        for doing in ["up", "start", "restart", "create"] {
            assert!(
                already_answering(doing, &note),
                "{doing} is starting the stack, so the note must be suppressed"
            );
        }
        for doing in ["logs", "exec", "ps", "sync"] {
            assert!(
                !already_answering(doing, &note),
                "{doing} does not start anything, so the note must survive"
            );
        }
        assert!(
            !already_answering(
                "up",
                "the service has not been able to reach the server for 4m"
            ),
            "only the stack-is-down note is noise to somebody starting the stack"
        );
    }

    #[test]
    fn how_long_is_said_in_units_a_person_reads() {
        assert_eq!(span(12), "12s");
        assert_eq!(span(600), "10m");
        assert_eq!(span(7200), "2h");
        assert_eq!(span(90), "1m");
        assert_eq!(span(5400), "1h");
    }

    #[test]
    fn restart_relaunches_only_an_installed_agent_with_a_binary_behind_it() {
        let here = std::env::current_exe().unwrap();
        let unit = |kind, exe: &Path| unit_text(kind, exe, Path::new("/tmp/service.log"));
        for kind in [Kind::Launchd, Kind::Systemd] {
            let mine = unit(kind, &here);
            assert_eq!(
                relaunch(false, Some(&mine), kind, Some(&here)),
                Relaunch::Off,
                "auto = false wins: the agent would exit at once"
            );
            assert_eq!(relaunch(false, None, kind, Some(&here)), Relaunch::Off);
            assert_eq!(
                relaunch(true, None, kind, Some(&here)),
                Relaunch::NotInstalled
            );
            assert_eq!(
                relaunch(true, Some(&mine), kind, Some(&here)),
                Relaunch::Go { elsewhere: None }
            );
            let gone = Path::new("/nonexistent/ulak-was-here/ulak");
            assert_eq!(
                relaunch(true, Some(&unit(kind, gone)), kind, Some(&here)),
                Relaunch::Vanished(gone.to_path_buf())
            );
            let other = Path::new("/bin/sh");
            assert_eq!(
                relaunch(true, Some(&unit(kind, other)), kind, Some(&here)),
                Relaunch::Go {
                    elsewhere: Some(other.to_path_buf())
                }
            );
            assert_eq!(
                relaunch(true, Some(&unit(kind, other)), kind, None),
                Relaunch::Go { elsewhere: None }
            );
        }
    }

    #[test]
    fn a_restart_is_done_only_once_a_newer_process_beats() {
        let mut beat = a_beat();
        assert_eq!(
            came_back(Some(&beat), 1000, true),
            CameBack::Fresh {
                pid: 4242,
                version: env!("CARGO_PKG_VERSION").into()
            }
        );
        assert_eq!(came_back(Some(&beat), 1001, true), CameBack::HandRun(4242));
        assert_eq!(
            came_back(Some(&beat), 1000, false),
            CameBack::Silent,
            "a pid that is not ours is no service at all"
        );
        assert_eq!(came_back(None, 1000, true), CameBack::Silent);
        beat.started_unix = 2000;
        assert!(matches!(
            came_back(Some(&beat), 1001, true),
            CameBack::Fresh { .. }
        ));
    }

    #[test]
    fn restart_writes_no_agent_and_retries_as_itself() {
        let mine = include_str!("agent.rs");
        let at = mine.find("pub fn restart()").expect("restart exists");
        let body = &mine[at..][..mine[at..].find("\n}\n").expect("restart ends")];
        assert!(!body.contains("write_private"), "restart wrote a file");
        assert!(!body.contains("install("), "restart installed");
        assert!(body.contains(r#"load(kind, &path, "ulak service restart")"#));
        let rotate = body.find("rotate_log(&log)").expect("restart rotates");
        let load = body.find("load(kind").expect("restart loads");
        assert!(
            rotate < load,
            "the log can only be rotated before the system reopens it"
        );
    }

    #[test]
    fn the_last_lines_are_counted_the_way_tail_counts_them() {
        let log = b"one\ntwo\nthree\n";
        assert_eq!(last_lines(log, 2), b"two\nthree\n");
        assert_eq!(last_lines(log, 3), log);
        assert_eq!(last_lines(log, 50), log, "fewer lines than asked: all");
        assert_eq!(last_lines(log, 0), b"", "0 is no backlog at all");
        assert_eq!(
            last_lines(b"one\ntwo", 1),
            b"two",
            "an unfinished line counts"
        );
        assert_eq!(last_lines(b"", 5), b"");
        assert_eq!(last_lines(b"\n\n", 1), b"\n", "an empty line is a line");
    }

    fn log_with(lines: usize) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("service.log");
        let text: String = (0..lines).map(|i| format!("line {i:06}\n")).collect();
        std::fs::write(&path, text).unwrap();
        (dir, path)
    }

    #[test]
    fn a_tail_across_read_steps_is_exact_and_ends_where_the_file_did() {
        let (_dir, path) = log_with(20_000);
        let mut file = File::open(&path).unwrap();
        let (tail, end) = tail_in(&mut file, 6_000).unwrap();
        assert_eq!(end, std::fs::metadata(&path).unwrap().len());
        let text = String::from_utf8(tail).unwrap();
        assert_eq!(text.lines().count(), 6_000);
        assert!(text.starts_with("line 014000\n"), "{}", &text[..24]);
        assert!(text.ends_with("line 019999\n"));

        let (none, end) = tail_in(&mut file, 0).unwrap();
        assert!(none.is_empty());
        assert_eq!(
            end,
            20_000 * 12,
            "with no backlog a follow starts at the end"
        );
    }

    #[test]
    fn a_plain_tail_writes_the_bytes_untouched_and_does_not_follow() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("service.log");
        std::fs::write(&path, b"a\n\xff\xfe odd\nlast\n").unwrap();
        let mut out = Vec::new();
        logs_in(&path, File::open(&path).unwrap(), 2, None, &mut out).unwrap();
        assert_eq!(out, b"\xff\xfe odd\nlast\n");
    }

    #[test]
    fn a_follow_that_is_told_to_stop_returns_after_the_backlog() {
        let (_dir, path) = log_with(3);
        let stop = AtomicBool::new(true);
        let mut out = Vec::new();
        logs_in(&path, File::open(&path).unwrap(), 1, Some(&stop), &mut out).unwrap();
        assert_eq!(out, b"line 000002\n");
    }

    fn follow(path: &Path) -> Follow {
        let file = File::open(path).unwrap();
        Follow {
            ino: file.metadata().unwrap().ino(),
            offset: file.metadata().unwrap().len(),
            file,
        }
    }

    fn append(path: &Path, text: &str) {
        let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    #[test]
    fn a_follow_sees_appends_a_truncation_and_a_replaced_file() {
        let (dir, path) = log_with(2);
        let mut f = follow(&path);
        let mut out = Vec::new();

        f.poll(&path, &mut out).unwrap();
        assert!(out.is_empty(), "nothing new, nothing printed");

        append(&path, "three\n");
        f.poll(&path, &mut out).unwrap();
        assert_eq!(out, b"three\n");

        out.clear();
        std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        append(&path, "fresh\n");
        f.poll(&path, &mut out).unwrap();
        assert_eq!(out, b"fresh\n");

        out.clear();
        append(&path, "last words\n");
        std::fs::rename(&path, dir.path().join("service.log.1")).unwrap();
        f.poll(&path, &mut out).unwrap();
        assert_eq!(out, b"last words\n", "missing for a moment is not an error");
        std::fs::write(&path, "new service\n").unwrap();
        f.poll(&path, &mut out).unwrap();
        assert_eq!(out, b"last words\nnew service\n");
        append(&path, "and more\n");
        f.poll(&path, &mut out).unwrap();
        assert_eq!(out, b"last words\nnew service\nand more\n");
    }

    #[test]
    fn a_closed_pipe_surfaces_as_broken_pipe_for_logs_to_end_quietly() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (_dir, path) = log_with(3);
        let err = logs_in(&path, File::open(&path).unwrap(), 2, None, &mut Closed).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    }

    /// `install` writes the unit before it asks the system to load it, and
    /// what it promises afterwards has to follow from what the system did.
    /// A unit `systemctl --user enable` never linked is started by nothing,
    /// at this login or the next — and with no user session to talk to, the
    /// file is not what needs checking. A unit that was enabled and only
    /// failed to start does come back at the next login, as a launchd
    /// agent always does.
    #[test]
    fn a_unit_systemd_never_enabled_is_not_promised_to_start_at_the_next_login() {
        let path = Path::new("/home/x/.config/systemd/user/ulak.service");
        // systemd 259, neither XDG_RUNTIME_DIR nor DBUS_SESSION_BUS_ADDRESS.
        let no_bus = "Failed to connect to user scope bus via local transport: $DBUS_SESSION_BUS_ADDRESS and $XDG_RUNTIME_DIR not defined (consider using --machine=<user>@.host --user to connect to bus of other user)";
        // What `run_tool` says when the binary is not there at all.
        let no_systemctl = "systemctl could not be run (No such file or directory (os error 2))";
        for say in [no_bus, no_systemctl] {
            let refused = systemd_refusal(say, false, path, "ulak service install");
            let said = ui::flatten(&refused.error);
            assert!(said.contains("no systemd user session"), "{said}");
            assert!(said.contains("ulak service run --foreground"), "{said}");
            assert!(said.contains("retry: ulak service install"), "{said}");
            assert!(
                !said.contains("systemd-analyze"),
                "the file is fine: {said}"
            );
            let note = not_loaded_note(refused.at_login);
            assert!(note.contains("nothing will start it"), "{note}");
            assert!(note.contains("ulak service run --foreground"), "{note}");
        }

        // A unit systemd read and rejected is a file worth checking, and
        // still one nothing will start.
        let rejected = systemd_refusal("Failed to enable unit: Invalid argument", false, path, "x");
        let said = ui::flatten(&rejected.error);
        assert!(said.contains("systemd-analyze --user verify"), "{said}");
        assert!(not_loaded_note(rejected.at_login).contains("nothing will start it"));

        // Enabled, and only the start failed: the next login picks it up.
        let enabled = systemd_refusal("Job for ulak.service failed", true, path, "x");
        assert_eq!(
            not_loaded_note(enabled.at_login),
            "the agent is in place and will start at your next login"
        );
    }

    /// `install --no-start` runs no `systemctl`, so it has enabled nothing:
    /// on systemd the unit starts at the next login only when an earlier
    /// install's `enable` link is already there, and otherwise the note
    /// names the command that makes it so. launchd reads the plist itself.
    #[test]
    fn a_unit_written_without_starting_is_promised_at_the_next_login_only_where_something_will_start_it()
     {
        let launchd = not_started_note(Kind::Launchd, true);
        assert_eq!(
            launchd,
            "not started now — it will start at your next login"
        );

        let written = not_started_note(Kind::Systemd, false);
        assert!(
            !written.contains("will start at your next login"),
            "{written}"
        );
        assert!(written.contains("nothing will start it"), "{written}");
        assert!(
            written.contains("systemctl --user enable ulak.service"),
            "{written}"
        );
        assert!(written.contains("ulak service install"), "{written}");

        let enabled = not_started_note(Kind::Systemd, true);
        assert!(enabled.contains("already enabled"), "{enabled}");
        assert!(
            enabled.contains("will start at your next login"),
            "{enabled}"
        );
        assert!(!enabled.contains("systemctl"), "{enabled}");

        // The link `enable` makes sits beside the unit, under whichever
        // config home the unit was written to.
        assert_eq!(
            enable_link(Path::new("/home/x/.config/systemd/user/ulak.service")),
            Some(PathBuf::from(
                "/home/x/.config/systemd/user/default.target.wants/ulak.service"
            ))
        );
    }

    /// With nobody at a terminal `ensure` installs nothing, so a dead
    /// service must not send an agent or a CI job to `install` on every
    /// compose command: its step is the hand-run service, or the switch.
    /// An agent already on disk is restarted by `install` whoever asks,
    /// but a unit systemd refused is on disk too, so a script is never
    /// left with `install` alone.
    #[test]
    fn a_dead_service_sends_a_script_to_the_hand_run_service_and_a_person_to_install() {
        let scripted = no_service_note(false, false);
        assert!(scripted.starts_with(NO_SERVICE), "{scripted}");
        assert!(
            scripted.contains("ulak service run --foreground"),
            "{scripted}"
        );
        assert!(scripted.contains("ULAK_SERVICE_AUTO=false"), "{scripted}");
        assert!(!scripted.contains("ulak service install"), "{scripted}");

        for installed in [false, true] {
            let said = no_service_note(true, installed);
            assert!(said.starts_with(NO_SERVICE), "{said}");
            assert!(said.ends_with("Start it: ulak service install"), "{said}");
            assert!(!said.contains("--foreground"), "{said}");
        }

        let written = no_service_note(false, true);
        assert!(written.starts_with(NO_SERVICE), "{written}");
        assert!(
            written.contains("Start it: ulak service install"),
            "{written}"
        );
        assert!(
            written.contains("ulak service run --foreground"),
            "{written}"
        );
    }

    /// No log yet says why, and the step depends on whether an agent is
    /// there to start — never running a service by hand, which prints
    /// to its own terminal and would leave the file absent.
    #[test]
    fn a_missing_log_says_what_writes_it_and_how_to_start_that() {
        let path = Path::new("/state/service/service.log");
        let said = ui::flatten(&no_log(path, false));
        assert!(
            said.contains("/state/service/service.log does not exist"),
            "{said}"
        );
        assert!(said.contains("ulak service install"), "{said}");
        let said = ui::flatten(&no_log(path, true));
        assert!(said.contains("ulak service restart"), "{said}");
        for installed in [false, true] {
            let said = ui::flatten(&no_log(path, installed));
            assert!(!said.contains("--foreground"), "{said}");
        }
    }

    #[test]
    fn a_heartbeat_survives_the_round_trip() {
        let json = serde_json::to_vec(&a_beat()).unwrap();
        let back: Beat = serde_json::from_slice(&json).unwrap();
        assert_eq!(back.pid, 4242);
        assert_eq!(back.schema, SCHEMA);
        let extra = br#"{"schema":1,"pid":7,"version":"9.9","exe":"/x","invented_later":true}"#;
        let back: Beat = serde_json::from_slice(extra).unwrap();
        assert_eq!(back.pid, 7);
        assert_eq!(back.updated_unix, 0);
    }

    #[test]
    fn the_next_step_names_only_what_would_work() {
        let go = Relaunch::Go { elsewhere: None };
        let gone = Relaunch::Vanished(PathBuf::from("/gone/ulak"));
        let by_hand = Some("ulak service run --foreground");
        let install = Some("ulak service install");
        for (relaunch, running, problem, want) in [
            (Some(&Relaunch::Off), false, false, by_hand),
            (Some(&Relaunch::Off), true, false, None),
            (None, false, false, by_hand),
            (Some(&Relaunch::NotInstalled), false, true, install),
            (Some(&Relaunch::NotInstalled), true, true, install),
            (Some(&gone), false, true, install),
            (Some(&go), false, true, Some("ulak service restart")),
            (Some(&go), true, false, None),
            (Some(&go), true, true, install),
        ] {
            assert_eq!(
                next_step(relaunch, running, problem),
                want,
                "{relaunch:?} running={running} problem={problem}"
            );
        }
    }

    fn report_of(state: &'static str, running: bool) -> Report {
        Report {
            state,
            installed: state != "not_installed",
            running,
            auto: true,
            pid: running.then_some(4242),
            version: running.then(|| "0.4.0".to_string()),
            summary: if running {
                "running (pid 4242, v0.4.0)".into()
            } else {
                "installed, NOT running".into()
            },
            problem: None,
            next: (!running).then(|| "ulak service restart".to_string()),
            agent: Some("/Users/x/Library/LaunchAgents/dev.ulak.plist".into()),
            log: Some("/Users/x/.local/state/ulak/service/service.log".into()),
            log_exists: running,
            stacks: Some(StackCount { live: 2, idle: 1 }),
        }
    }

    fn plain() -> ui::Style {
        ui::Style {
            dim: "",
            red: "",
            green: "",
            yellow: "",
            blue: "",
            bold: "",
            off: "",
        }
    }

    #[test]
    fn service_status_names_the_pid_the_files_and_the_next_step() {
        assert_eq!(
            report_lines(&report_of("running", true), &plain()),
            vec![
                "service   running (pid 4242, v0.4.0)",
                "agent     /Users/x/Library/LaunchAgents/dev.ulak.plist",
                "log       /Users/x/.local/state/ulak/service/service.log",
                "stacks    2 live · 1 idle",
            ]
        );
        let stopped = report_lines(&report_of("stopped", false), &plain());
        assert_eq!(
            stopped.last().map(String::as_str),
            Some("now       ulak service restart")
        );
        assert!(stopped.iter().any(|l| l.ends_with("(not written yet)")));

        let mut none = report_of("not_installed", false);
        none.agent = None;
        none.auto = false;
        none.next = None;
        let lines = report_lines(&none, &plain());
        assert!(lines.contains(&"agent     not installed".to_string()));
        assert!(lines.iter().any(|l| l.contains("[service] auto = false")));
        assert!(!lines.iter().any(|l| l.starts_with("now")));
    }

    #[test]
    fn the_service_status_json_shape_is_pinned() {
        let json = ui::json_text(&report_of("running", true)).unwrap();
        insta::assert_snapshot!(json);
        let value: serde_json::Value = serde_json::to_value(report_of("stopped", false)).unwrap();
        assert_eq!(value["pid"], serde_json::Value::Null);
        assert_eq!(value["next"], "ulak service restart");
    }
}
