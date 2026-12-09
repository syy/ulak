mod common;

use std::time::{Duration, Instant};

use common::{TestServer, Workspace, extract_remote_dir};

// Two ConnectTimeout=10 attempts plus startup is ~20 s; a minute tolerates loaded CI.
const CEILING: Duration = Duration::from_secs(60);

fn unreachable_workspace() -> Workspace {
    let ws = Workspace::new();
    // A literal IP: an unresolvable name fails instantly, while 192.0.2.1 swallows the SYN.
    std::fs::write(ws.project.join("ulak.local.toml"), "host = \"192.0.2.1\"\n").unwrap();
    ws
}

#[test]
fn commands_against_an_unreachable_server_give_up_and_say_why() {
    for command in ["status", "sync", "doctor"] {
        let ws = unreachable_workspace();
        let started = Instant::now();
        let out = ws.ulak_alone().arg(command).output().unwrap();
        let took = started.elapsed();

        assert!(
            took < CEILING,
            "`ulak {command}` waited {took:?} — an unbounded wait is back"
        );
        assert!(
            !out.status.success(),
            "`ulak {command}` must fail against a server that never answers"
        );
        // Both streams: `status` and `sync` fail on stderr, but doctor's report goes to stdout.
        let said = String::from_utf8_lossy(&out.stdout).to_string()
            + &String::from_utf8_lossy(&out.stderr);
        assert!(
            said.contains("now"),
            "`ulak {command}` left the user with nowhere to go:\n{said}"
        );
    }
}

#[test]
fn a_link_that_dies_mid_session_fails_fast_and_comes_back() {
    let Some(server) = TestServer::start() else {
        return;
    };
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    ws.write("site/index.html", "before-the-break");

    let out = ws.ulak(&server).arg("sync").output().unwrap();
    assert!(out.status.success(), "the first sync must work");
    let remote_dir = extract_remote_dir(&String::from_utf8_lossy(&out.stderr)).expect("remote dir");

    server.break_link();
    let started = Instant::now();
    let out = ws.ulak(&server).arg("sync").output().unwrap();
    let took = started.elapsed();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();

    assert!(
        !out.status.success(),
        "a sync over a dead link must not report success:\n{stderr}"
    );
    assert!(
        took < CEILING,
        "a dead link held the command for {took:?} — this is the 13-minute hang coming back"
    );
    assert!(
        stderr.contains("now"),
        "a dead link must still leave the user somewhere to go:\n{stderr}"
    );

    server.heal_link();
    ws.write("site/index.html", "after-the-break");
    ws.ulak(&server).arg("sync").assert().success();
    let cat = server.ssh(&format!("cat {remote_dir}/site/index.html"));
    assert_eq!(
        String::from_utf8_lossy(&cat.stdout).trim(),
        "after-the-break",
        "the edit made while the link was down must arrive once it is back"
    );

    if let Some((hash_dir, _)) = remote_dir.rsplit_once('/') {
        server.ssh(&format!("rm -rf {hash_dir}"));
    }
}
