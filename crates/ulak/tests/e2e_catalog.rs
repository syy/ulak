mod common;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{ChildGuard, TestServer, Workspace, extract_remote_dir};

fn wired(server: &TestServer) -> Workspace {
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    ws
}

// In flight shows as `.blob.bin.<random>` while sending and `.ulak-partial/blob.bin`
// once cut short; neither is the finished file.
fn wait_until_the_blob_is_half_sent(
    server: &TestServer,
    remote_dir: &str,
    within: Duration,
) -> Result<(), String> {
    let deadline = Instant::now() + within;
    loop {
        let seen = server.ssh(&format!(
            "ls -a {remote_dir} {remote_dir}/.ulak-partial 2>/dev/null"
        ));
        let listing = String::from_utf8_lossy(&seen.stdout).into_owned();
        if listing
            .lines()
            .any(|l| l.contains("blob.bin") && l.trim() != "blob.bin")
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(listing);
        }
    }
}

// Short: socket paths must stay under the ~104-byte unix limit. Private: the kill must
// not reach masters other tests on this shared server are using.
fn private_control_dir() -> PathBuf {
    let dir = PathBuf::from(format!("/tmp/ulak-cat-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("private control dir");
    dir
}

fn sockets_in(dir: &Path) -> Vec<String> {
    let mut found: Vec<String> = std::fs::read_dir(dir.join("ulak"))
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found
}

// SIGKILL leaves the socket standing; a master asked to exit removes it, which is not
// the state under test.
fn kill_masters_under(dir: &Path) {
    let _ = std::process::Command::new("pkill")
        .arg("-9")
        .arg("-f")
        .arg(dir.display().to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    // pkill returns before the kernel reaps them; a socket check racing the death would
    // pass for the wrong reason.
    std::thread::sleep(Duration::from_millis(300));
}

fn sync_and_locate(ws: &Workspace, server: &TestServer) -> String {
    let out = ws.ulak(server).arg("sync").output().unwrap();
    assert!(
        out.status.success(),
        "sync failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    extract_remote_dir(&String::from_utf8_lossy(&out.stderr)).expect("remote dir")
}

#[test]
fn odd_names_symlinks_and_the_exec_bit_all_survive_the_trip() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);

    ws.write("with space/ünïcode filé nâme.txt", "unicode-ok");
    ws.write("bin/tool.sh", "#!/bin/sh\necho tool");
    let tool = ws.project.join("bin/tool.sh");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("bin/tool.sh", ws.project.join("link-in")).unwrap();
    std::os::unix::fs::symlink("/etc/hostname", ws.project.join("link-out")).unwrap();

    let remote_dir = sync_and_locate(&ws, &server);

    let cat = server.ssh(&format!(
        "cat '{remote_dir}/with space/ünïcode filé nâme.txt'"
    ));
    assert_eq!(String::from_utf8_lossy(&cat.stdout).trim(), "unicode-ok");
    assert!(
        server
            .ssh(&format!("test -x {remote_dir}/bin/tool.sh"))
            .status
            .success(),
        "exec bit lost"
    );
    for link in ["link-in", "link-out"] {
        assert!(
            server
                .ssh(&format!("test -L {remote_dir}/{link}"))
                .status
                .success(),
            "{link} must arrive as a symlink"
        );
    }

    ws.forget_on_server(&server);
}

#[test]
fn a_case_only_rename_leaves_exactly_the_new_casing_on_the_server() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);

    ws.write("Foo.txt", "cased");
    let remote_dir = sync_and_locate(&ws, &server);
    std::fs::rename(ws.project.join("Foo.txt"), ws.project.join("foo.txt")).unwrap();
    ws.ulak(&server).arg("sync").assert().success();

    let ls = server.ssh(&format!(
        "ls {remote_dir} | grep -i '^foo.txt$' | sort | tr '\\n' ' '"
    ));
    assert_eq!(
        String::from_utf8_lossy(&ls.stdout).trim(),
        "foo.txt",
        "exactly the new casing must survive on the case-sensitive server"
    );

    ws.forget_on_server(&server);
}

#[test]
fn compose_file_order_profiles_and_env_interpolation_reach_the_remote_model() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);

    ws.write(
        "base.yaml",
        "services:\n  app:\n    image: base:${TAG:-none}\n  extra:\n    image: alpine:3.20\n    profiles: [\"debug\"]\n",
    );
    ws.write(
        "override.yaml",
        "services:\n  app:\n    image: override:1\n",
    );
    ws.write(".env", "TAG=interp-worked\n");
    ws.ulak(&server).arg("sync").assert().success();

    let out = ws
        .ulak(&server)
        .env("COMPOSE_FILE", "base.yaml:override.yaml")
        .args(["docker", "compose", "config", "--format", "json"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success(), "remote config failed:\n{text}");
    assert!(
        text.contains("override:1"),
        "-f order was not preserved remotely:\n{text}"
    );
    assert!(
        !text.contains("\"extra\""),
        "profile-gated service must be absent without the profile:\n{text}"
    );

    let out = ws
        .ulak(&server)
        .env("COMPOSE_FILE", "override.yaml:base.yaml")
        .args(["docker", "compose", "config", "--format", "json"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        text.contains("base:interp-worked"),
        "reversed -f order / .env interpolation broken:\n{text}"
    );

    let out = ws
        .ulak(&server)
        .env("COMPOSE_FILE", "base.yaml")
        .env("COMPOSE_PROFILES", "debug")
        .args(["docker", "compose", "config", "--services"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        text.contains("extra"),
        "COMPOSE_PROFILES was not captured:\n{text}"
    );

    ws.forget_on_server(&server);
}

#[test]
fn an_override_file_a_profile_flag_and_several_env_files_resolve_remotely() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);

    ws.write("compose.yaml", "services:\n  app:\n    image: base:1\n");
    ws.write(
        "compose.override.yaml",
        "services:\n  app:\n    image: auto-override:1\n",
    );
    ws.ulak(&server).arg("sync").assert().success();
    let out = ws
        .ulak(&server)
        .args(["docker", "compose", "config", "--format", "json"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        text.contains("auto-override:1"),
        "compose.override.yaml must auto-load remotely:\n{text}"
    );
    std::fs::remove_file(ws.project.join("compose.override.yaml")).unwrap();

    ws.write(
        "compose.yaml",
        "services:\n  app:\n    image: base:1\n  extra:\n    image: alpine:3.20\n    profiles: [\"debug\"]\n",
    );
    ws.write("a.env", "ONLY_A=1\nSHARED=from-a\n");
    ws.write("b.env", "SHARED=from-b\n");
    let compose = std::fs::read_to_string(ws.project.join("compose.yaml")).unwrap();
    let with_env = compose.replace(
        "  app:\n    image: base:1\n",
        "  app:\n    image: base:1\n    env_file: [a.env, b.env]\n",
    );
    std::fs::write(ws.project.join("compose.yaml"), with_env).unwrap();
    ws.ulak(&server).arg("sync").assert().success();

    let out = ws
        .ulak(&server)
        .args([
            "docker",
            "compose",
            "--profile",
            "debug",
            "config",
            "--services",
        ])
        .output()
        .unwrap();
    let services = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        services.contains("extra"),
        "--profile flag must reach the remote compose:\n{services}"
    );
    let out = ws
        .ulak(&server)
        .args(["docker", "compose", "config", "--services"])
        .output()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("extra"),
        "profile service must stay hidden without the flag"
    );

    let out = ws
        .ulak(&server)
        .args(["docker", "compose", "config", "--format", "json"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        text.contains("\"ONLY_A\": \"1\"") && text.contains("\"SHARED\": \"from-b\""),
        "multiple env_file entries must merge with later-wins:\n{text}"
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_tilde_volume_belongs_to_the_remote_home_and_is_missing_there() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);

    ws.write(
        "compose.yaml",
        "services:\n  app:\n    image: alpine:3.20\n    volumes:\n      - ~/ulak-e2e-tilde:/x\n",
    );
    let out = ws.ulak(&server).arg("doctor").output().unwrap();
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success(),
        "a missing tilde path must fail doctor:\n{text}"
    );
    assert!(
        text.contains("MISSING") && text.contains("ulak-e2e-tilde"),
        "tilde volume must classify out-of-root:\n{text}"
    );

    ws.forget_on_server(&server);
}

#[test]
fn an_interrupted_sync_converges_on_the_next_one() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let remote_dir = sync_and_locate(&ws, &server);

    let big = ws.project.join("blob.bin");
    // Block size in bytes: `bs=1m` is BSD-only and GNU dd rejects it.
    let out = std::process::Command::new("dd")
        .args(["if=/dev/urandom", "bs=1048576", "count=40"])
        .arg(format!("of={}", big.display()))
        .output()
        .expect("dd");
    assert!(
        out.status.success(),
        "could not create the big file: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );

    let mut child = ws
        .ulak_raw(&server)
        .arg("sync")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let caught = wait_until_the_blob_is_half_sent(&server, &remote_dir, Duration::from_secs(60));
    let _ = child.kill();
    let _ = child.wait();
    if let Err(listing) = caught {
        panic!(
            "the blob was never half-sent, so the kill landed outside the transfer and \
             the convergence below would be two ordinary syncs agreeing with each \
             other; the workspace held:\n{listing}"
        );
    }

    ws.ulak(&server).arg("sync").assert().success();
    let local_sum = std::process::Command::new("/sbin/md5")
        .arg("-q")
        .arg(&big)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| {
            let o = std::process::Command::new("md5sum")
                .arg(&big)
                .output()
                .unwrap();
            String::from_utf8_lossy(&o.stdout)
                .split_whitespace()
                .next()
                .unwrap()
                .to_string()
        });
    let remote = server.ssh(&format!("md5sum {remote_dir}/blob.bin"));
    let remote_sum = String::from_utf8_lossy(&remote.stdout)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string();
    assert_eq!(local_sum, remote_sum, "content diverged after interrupt");
    std::fs::remove_file(&big).unwrap();
    ws.ulak(&server).arg("sync").assert().success();

    ws.forget_on_server(&server);
}

#[test]
fn ten_thousand_files_all_arrive_and_the_no_op_sync_sends_nothing() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let remote_dir = sync_and_locate(&ws, &server);

    for d in 0..100 {
        let dir = ws.project.join(format!("many/d{d:02}"));
        std::fs::create_dir_all(&dir).unwrap();
        for f in 0..100 {
            std::fs::write(dir.join(format!("f{f:02}.txt")), b"x").unwrap();
        }
    }
    ws.ulak(&server).arg("sync").assert().success();

    let count = server.ssh(&format!("find {remote_dir}/many -type f | wc -l"));
    assert_eq!(
        String::from_utf8_lossy(&count.stdout).trim(),
        "10000",
        "all 10k files must arrive"
    );

    let out = ws.ulak(&server).arg("sync").output().unwrap();
    assert!(
        out.status.success(),
        "the no-op sync failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let said = String::from_utf8_lossy(&out.stderr);
    // Not timed: over a WAN, stat'ing 10k paths can dominate; the itemized receipt is the proof.
    assert!(
        said.contains("synced 0 change(s), 0 deletion(s)"),
        "the second sync must transfer nothing, got:\n{said}"
    );

    std::fs::remove_dir_all(ws.project.join("many")).unwrap();
    ws.ulak(&server)
        .args(["sync", "--max-delete", "10200"])
        .assert()
        .success();

    ws.forget_on_server(&server);
}

#[test]
fn two_syncs_of_one_workspace_serialize_and_the_second_says_it_is_waiting() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);

    ws.write("concurrent.txt", "v1");
    ws.ulak(&server).arg("sync").assert().success();
    let ids = ws.workspace_ids();
    let id = ids.first().expect("the first sync registers the workspace");
    let lock_path = ws
        .home
        .join(".local/state/ulak/locks")
        .join(format!("{id}.lock"));
    assert!(
        lock_path.is_file(),
        "the workspace lock is not where the product puts it ({}), so this scenario \
         would be holding a file nobody contends for",
        lock_path.display()
    );

    let held = std::fs::File::open(&lock_path).expect("open the workspace lock");
    held.lock().expect("hold the workspace lock");

    let waiting = ws
        .ulak_raw(&server)
        .arg("sync")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn the queued sync");
    let mut waiting = ChildGuard(waiting);
    // Taken before the wait and read only after release: reading to EOF blocks until the
    // child exits, and it cannot exit while this process holds the lock.
    let mut pipe = waiting.0.stderr.take().expect("the queued sync's stderr");
    // Long enough to reach the lock; a sync that walked through it would have finished.
    std::thread::sleep(Duration::from_secs(5));
    assert!(
        waiting
            .0
            .try_wait()
            .expect("poll the queued sync")
            .is_none(),
        "a second ulak went through a lock this process is holding — the workspace \
         lock is not cross-process, and two reconciles can interleave over one tree"
    );

    drop(held);
    let mut said = String::new();
    pipe.read_to_string(&mut said)
        .expect("read the queued sync");
    let status = waiting
        .0
        .wait()
        .expect("the queued sync should finish once the lock is free");
    assert!(
        status.success(),
        "the queued sync failed once the lock was free:\n{said}"
    );
    assert!(
        said.contains("waiting for it to finish"),
        "a wait the user cannot see is a hang; it has to be said out loud:\n{said}"
    );

    let mut a = ws
        .ulak_raw(&server)
        .arg("sync")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut b = ws
        .ulak_raw(&server)
        .arg("sync")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let sa = a.wait().unwrap();
    let sb = b.wait().unwrap();
    assert!(
        sa.success() && sb.success(),
        "concurrent syncs must both succeed (serialized), got {sa:?} / {sb:?}"
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_fifteen_service_stack_comes_up_and_reports_every_one_running() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    server.needs_image("alpine:3.20");
    let ws = wired(&server);

    let mut compose = String::from("services:\n");
    for i in 0..15 {
        compose.push_str(&format!(
            "  svc{i:02}:\n    image: alpine:3.20\n    command: [\"sleep\", \"120\"]\n"
        ));
    }
    ws.write("compose.yaml", &compose);
    ws.ulak(&server)
        .args(["docker", "compose", "up", "-d"])
        .assert()
        .success();

    let out = ws
        .ulak(&server)
        .args([
            "docker",
            "compose",
            "ps",
            "--services",
            "--status",
            "running",
        ])
        .output()
        .unwrap();
    let running = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.starts_with("svc"))
        .count();
    assert_eq!(running, 15, "all 15 services must be running");

    ws.ulak(&server)
        .args(["docker", "compose", "down"])
        .assert()
        .success();

    ws.forget_on_server(&server);
}

#[test]
fn a_control_master_killed_under_ulak_does_not_take_the_next_command_with_it() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let masters = private_control_dir();

    let mut warm = ws.ulak(&server);
    warm.env("XDG_RUNTIME_DIR", &masters);
    warm.arg("sync").assert().success();
    let sockets = sockets_in(&masters);
    assert!(
        !sockets.is_empty(),
        "no control socket appeared under {} — multiplexing is off, and there is \
         nothing here to kill",
        masters.display()
    );

    kill_masters_under(&masters);
    let survivors = sockets_in(&masters);
    assert_eq!(
        survivors, sockets,
        "the socket file went with the master, so the next command opens a fresh \
         connection and this scenario is not standing in front of anything"
    );

    ws.write("after-the-death.txt", "alive");
    let mut next = ws.ulak(&server);
    next.env("XDG_RUNTIME_DIR", &masters);
    let out = next.arg("sync").output().unwrap();
    assert!(
        out.status.success(),
        "a stale control socket broke the next command:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let ids = ws.workspace_ids();
    let id = ids.first().expect("a workspace was registered");
    let root = ws.remote_workspace_root(id);
    assert!(
        server
            .ssh(&format!("test -e {root}/proj/after-the-death.txt"))
            .status
            .success(),
        "the command reported success without the edit reaching the server"
    );

    kill_masters_under(&masters);
    let _ = std::fs::remove_dir_all(&masters);
    ws.forget_on_server(&server);
}
