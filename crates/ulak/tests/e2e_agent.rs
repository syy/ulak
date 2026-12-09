mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::Workspace;

struct Sandbox {
    ws: Workspace,
    calls: PathBuf,
    bin: PathBuf,
}

impl Sandbox {
    fn new() -> Sandbox {
        let ws = Workspace::new();
        let bin = ws.home.join("fake-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let calls = ws.home.join("system-calls.log");
        for tool in ["launchctl", "systemctl", "loginctl"] {
            let shim = bin.join(tool);
            // The real `print` exits non-zero once a job is gone; answering "loaded"
            // here would make every install wait out the grace period.
            std::fs::write(
                &shim,
                format!(
                    "#!/bin/sh\necho \"{tool} $*\" >> {}\n\
                     case \"$1\" in print) exit 1 ;; esac\nexit 0\n",
                    calls.display()
                ),
            )
            .unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        Sandbox { ws, calls, bin }
    }

    fn ulak(&self) -> assert_cmd::Command {
        let mut cmd = self.ws.ulak_alone();
        cmd.env(
            "PATH",
            format!(
                "{}:{}",
                self.bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        );
        cmd
    }

    fn system_calls(&self) -> String {
        std::fs::read_to_string(&self.calls).unwrap_or_default()
    }

    fn unit(&self) -> Option<PathBuf> {
        let candidates = [
            self.ws.home.join("Library/LaunchAgents/dev.ulak.plist"),
            self.ws.home.join(".config/systemd/user/ulak.service"),
        ];
        candidates.into_iter().find(|p| p.is_file())
    }
}

#[test]
fn the_installed_unit_is_what_brings_the_service_back() {
    let sb = Sandbox::new();

    sb.ulak()
        .args(["service", "install", "--no-start"])
        .assert()
        .success();

    let unit = sb
        .unit()
        .expect("install must write a unit for this platform");
    let text = std::fs::read_to_string(&unit).unwrap();

    assert!(
        !text.contains("--foreground"),
        "the unit must never pass --foreground:\n{text}"
    );
    assert!(text.contains("service"), "{text}");

    let exe = assert_cmd::cargo::cargo_bin("ulak");
    let exe = exe.canonicalize().unwrap_or(exe);
    assert!(
        text.contains(&exe.display().to_string()),
        "the unit must name the running binary ({}):\n{text}",
        exe.display()
    );

    if cfg!(target_os = "macos") {
        // launchd enforces a 10 s minimum runtime, so plain `KeepAlive = true` respawns a
        // clean `auto = false` exit thousands of times a day.
        assert!(text.contains("<key>SuccessfulExit</key>"), "{text}");
        assert!(text.contains("<key>RunAtLoad</key>"), "{text}");
    } else {
        assert!(text.contains("Restart=on-failure"), "{text}");
        assert!(!text.contains("Restart=always"), "{text}");
        assert!(text.contains("KillMode=control-group"), "{text}");
    }

    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&unit).unwrap().permissions().mode() & 0o777,
        0o600
    );

    sb.ulak()
        .args(["service", "install", "--no-start"])
        .assert()
        .success();
    assert_eq!(std::fs::read_to_string(&unit).unwrap(), text);

    assert_eq!(
        sb.system_calls(),
        "",
        "install --no-start must not call launchctl/systemctl"
    );
}

#[test]
fn starting_it_asks_the_system_in_the_one_shape_that_works() {
    let sb = Sandbox::new();
    let out = sb.ulak().args(["service", "install"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let calls = sb.system_calls();
    let unit = sb.unit().expect("a unit was written").display().to_string();
    if cfg!(target_os = "macos") {
        let boot = calls.find("launchctl bootout gui/").expect(&calls);
        let strap = calls.find("launchctl bootstrap gui/").expect(&calls);
        assert!(boot < strap, "bootstrap refuses a loaded label:\n{calls}");
        // `bootout` returns while launchd is still tearing the job down; bootstrapping
        // straight after fails with `5: Input/output error`.
        let waited = calls.find("launchctl print gui/").expect(&calls);
        assert!(
            boot < waited && waited < strap,
            "the old label must be waited out between bootout and bootstrap:\n{calls}"
        );
        assert!(
            calls.contains(&unit),
            "bootstrap must name the file it just wrote:\n{calls}"
        );
    } else {
        assert!(calls.contains("systemctl --user daemon-reload"), "{calls}");
        let enable = calls
            .find("systemctl --user enable ulak.service")
            .expect(&calls);
        let restart = calls
            .find("systemctl --user restart ulak.service")
            .expect(&calls);
        assert!(enable < restart, "restart must follow enable:\n{calls}");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains("enable-linger"), "{said}");
        assert!(!calls.contains("loginctl"), "{calls}");
    }
}

#[test]
fn uninstall_is_one_command_and_says_the_truth_either_way() {
    let sb = Sandbox::new();

    sb.ulak()
        .args(["service", "uninstall"])
        .assert()
        .success()
        .stderr(predicates::str::contains("no service agent"));
    assert_eq!(sb.system_calls(), "", "there was nothing to boot out");

    sb.ulak()
        .args(["service", "install", "--no-start"])
        .assert()
        .success();
    assert!(sb.unit().is_some());

    sb.ulak()
        .args(["service", "uninstall"])
        .assert()
        .success()
        .stderr(predicates::str::contains("agent removed"));
    assert!(
        sb.unit().is_none(),
        "the unit file must be gone after uninstall"
    );

    let calls = sb.system_calls();
    let stopped = if cfg!(target_os = "macos") {
        calls.contains("launchctl bootout")
    } else {
        calls.contains("systemctl --user disable --now")
    };
    assert!(
        stopped,
        "uninstall must stop the running service: {calls:?}"
    );
}

#[test]
fn uninstall_closes_the_tunnels_the_service_owned() {
    let sb = Sandbox::new();

    // A `sleep` spelled as the service's ssh: the sweep reads argv through `ps`. A real ssh
    // inherits the runner's config and can die early, leaving a `<defunct>` line.
    use std::os::unix::process::CommandExt;
    let mut orphan = common::ChildGuard(
        Command::new("sleep")
            .arg0("ssh -o SendEnv=ULAK_TUNNEL -N stand-in-for-a-tunnel")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn a stand-in tunnel"),
    );
    let pid = orphan.0.id();
    let stack = sb.ws.stacks_dir().join("aaaaaaaaaaaaaaaa");
    std::fs::create_dir_all(&stack).unwrap();
    std::fs::write(stack.join("tunnels.pid"), pid.to_string()).unwrap();

    sb.ulak()
        .args(["service", "install", "--no-start"])
        .assert()
        .success();
    // Checked before uninstall, so a stand-in that died on its own is not blamed on the sweep.
    assert!(
        orphan.0.try_wait().unwrap().is_none(),
        "the stand-in tunnel (pid {pid}) died before uninstall could sweep \
         it — there was nothing left to close, so this test can say nothing \
         about whether uninstall closes tunnels"
    );

    let out = sb.ulak().args(["service", "uninstall"]).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    if !said.contains("port tunnel") {
        // SIGTERM means the sweep closed it silently; any other end means nothing was tested.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut ended = orphan.0.try_wait().unwrap();
        while ended.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
            ended = orphan.0.try_wait().unwrap();
        }
        let ended = ended.map_or("is still running".to_string(), |s| format!("ended: {s}"));
        panic!(
            "uninstall did not report closing the tunnel (pid {pid}); the stand-in {ended}:\n{said}"
        );
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    while orphan.0.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "uninstall left a tunnel holding a local port (pid {pid})"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !stack.join("tunnels.pid").exists(),
        "and the ledger entry must go with it"
    );
}

#[test]
fn ordinary_commands_never_touch_the_system_without_a_terminal() {
    let sb = Sandbox::new();

    for args in [vec!["doctor"], vec!["status"], vec!["sync", "--dry-run"]] {
        let _ = sb.ulak().args(&args).output().unwrap();
    }
    assert_eq!(
        sb.system_calls(),
        "",
        "no command may install a login item where nobody can read about it"
    );
    assert!(
        sb.unit().is_none(),
        "and no unit may appear behind a script's back"
    );
}

#[test]
fn the_off_switch_is_an_exit_the_system_leaves_alone() {
    let sb = Sandbox::new();
    let global = sb.ws.home.join(".config/ulak/config.toml");
    std::fs::create_dir_all(global.parent().unwrap()).unwrap();
    std::fs::write(&global, "[service]\nauto = false\n").unwrap();

    let started = Instant::now();
    let out = sb.ulak().args(["service", "run"]).output().unwrap();
    assert!(
        out.status.success(),
        "a service told not to run must exit 0, or the system revives it forever:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "and it must exit at once, not after doing work"
    );
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("auto = false"), "{said}");
    assert!(said.contains("--foreground"), "{said}");

    assert!(sb.unit().is_none());
    assert_eq!(sb.system_calls(), "");
}

#[test]
fn the_service_log_does_not_grow_forever_in_silence() {
    let sb = Sandbox::new();
    let log = sb.ws.home.join(".local/state/ulak/service/service.log");
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    std::fs::write(&log, vec![b'x'; 9 * 1024 * 1024]).unwrap();

    sb.ulak()
        .args(["service", "install", "--no-start"])
        .assert()
        .success()
        .stderr(predicates::str::contains("kept as"));

    assert!(
        log.with_extension("log.1").is_file(),
        "the grown log must be kept, not deleted"
    );
    assert!(
        !log.exists() || std::fs::metadata(&log).unwrap().len() == 0,
        "and the service must start writing to a fresh one"
    );

    std::fs::write(&log, b"one line\n").unwrap();
    sb.ulak()
        .args(["service", "install", "--no-start"])
        .assert()
        .success();
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "one line\n");
}

#[test]
fn an_agent_pointing_at_a_binary_that_is_gone_is_named() {
    let sb = Sandbox::new();
    let moved = sb.ws.home.join("moved-ulak");
    std::fs::copy(assert_cmd::cargo::cargo_bin("ulak"), &moved).unwrap();

    // Install from the copy. Another test thread forking mid-copy can hold its write fd,
    // so running the copy may fail with ETXTBSY for a moment.
    let mut install = Command::new(&moved);
    install
        .current_dir(&sb.ws.project)
        .env("HOME", &sb.ws.home)
        .env("XDG_STATE_HOME", sb.ws.home.join(".local/state"))
        .env_remove("XDG_CONFIG_HOME")
        .args(["service", "install", "--no-start"]);
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        match install.status() {
            Err(e)
                if e.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            other => break other.expect("install from the copy"),
        }
    };
    assert!(status.success());
    std::fs::remove_file(&moved).unwrap();

    // doctor stops at "server not configured", but the local rows print before that.
    let out = sb.ulak().arg("doctor").output().unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        said.contains("moved-ulak"),
        "doctor must name the binary the agent points at:\n{said}"
    );
    assert!(
        said.contains("ulak service install"),
        "and the command that repoints it:\n{said}"
    );
}

#[test]
fn the_running_service_says_who_it_is() {
    let sb = Sandbox::new();
    let beat = sb.ws.home.join(".local/state/ulak/service/heartbeat.json");

    let mut child = {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ulak"));
        cmd.current_dir(&sb.ws.project)
            .env("HOME", &sb.ws.home)
            .env("XDG_STATE_HOME", sb.ws.home.join(".local/state"))
            .env_remove("XDG_CONFIG_HOME")
            .args(["service", "run", "--foreground"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        common::ChildGuard(cmd.spawn().expect("spawn service"))
    };

    let value = wait_for_json(&beat, 20).expect("the service must report that it is running");
    assert_eq!(value["schema"], 1);
    assert_eq!(
        value["pid"].as_u64(),
        Some(child.0.id() as u64),
        "the heartbeat must name the process that wrote it: {value}"
    );
    assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
    assert!(
        value["exe"].as_str().unwrap_or_default().contains("ulak"),
        "and the binary it came from, so an upgrade can be noticed: {value}"
    );
    let first = value["updated_unix"].as_u64().unwrap_or(0);
    assert!(first > 0);
    assert_eq!(value["started_unix"].as_u64(), Some(first));

    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&beat).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let _ = child.0.kill();
    let _ = child.0.wait();
}

#[test]
fn a_second_service_leaves_the_first_one_in_charge() {
    let sb = Sandbox::new();
    let beat = sb.ws.home.join(".local/state/ulak/service/heartbeat.json");

    let mut first = {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ulak"));
        cmd.current_dir(&sb.ws.project)
            .env("HOME", &sb.ws.home)
            .env("XDG_STATE_HOME", sb.ws.home.join(".local/state"))
            .env_remove("XDG_CONFIG_HOME")
            .args(["service", "run", "--foreground"])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        common::ChildGuard(cmd.spawn().expect("spawn first service"))
    };
    wait_for_json(&beat, 20).expect("the first service must take ownership");

    let started = Instant::now();
    let second = sb
        .ulak()
        .args(["service", "run", "--foreground"])
        .output()
        .unwrap();
    assert!(second.status.success(), "the duplicate must leave cleanly");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the duplicate waited instead of leaving"
    );
    let said = String::from_utf8_lossy(&second.stderr);
    assert!(said.contains("already running"), "{said}");
    assert!(
        first.0.try_wait().unwrap().is_none(),
        "the original service must remain in charge"
    );

    let _ = first.0.kill();
    let _ = first.0.wait();
}

#[test]
fn an_intent_file_cannot_point_the_service_somewhere_else() {
    let sb = Sandbox::new();
    let elsewhere = sb.ws.home.join("not-my-project");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::fs::write(elsewhere.join("compose.yaml"), "services: {}\n").unwrap();

    let planted = sb.ws.stacks_dir().join("0123456789abcdef");
    std::fs::create_dir_all(&planted).unwrap();
    std::fs::write(
        planted.join("desired.json"),
        serde_json::json!({
            "schema": 2,
            "live": true,
            "workspace_id": "fedcba9876543210",
            "destination": "planted-server",
            "identity": "planted-project",
            "cwd": elsewhere.display().to_string(),
            "argv_globals": [
                "-f", elsewhere.join("compose.yaml").display().to_string(),
                "--project-directory", elsewhere.display().to_string(),
            ],
            "compose_env": {},
            "updated_unix": 1,
        })
        .to_string(),
    )
    .unwrap();

    let log = sb.ws.home.join("service-refusal.log");
    let mut child = {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ulak"));
        cmd.current_dir(&sb.ws.project)
            .env("HOME", &sb.ws.home)
            .env("XDG_STATE_HOME", sb.ws.home.join(".local/state"))
            .env_remove("XDG_CONFIG_HOME")
            .args(["service", "run", "--foreground"])
            .stdout(Stdio::null())
            .stderr(Stdio::from(std::fs::File::create(&log).unwrap()));
        common::ChildGuard(cmd.spawn().expect("spawn service"))
    };

    let said = wait_for_text(&log, "does not match its stack or sync workspace", 20);
    let _ = child.0.kill();
    let _ = child.0.wait();

    assert!(
        said.contains("does not match its stack or sync workspace"),
        "the service must refuse an intent whose paths do not belong to it; it said:\n{said}"
    );
    assert!(
        said.contains("ulak docker compose up -d"),
        "and say how to declare it properly: {said}"
    );
    assert!(
        !planted.join("status.json").exists(),
        "a refused stack must not be maintained at all"
    );
}

fn wait_for_json(path: &Path, secs: u64) -> Option<serde_json::Value> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
        {
            return Some(v);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn wait_for_text(path: &Path, needle: &str, secs: u64) -> String {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if text.contains(needle) || Instant::now() >= deadline {
            return text;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
