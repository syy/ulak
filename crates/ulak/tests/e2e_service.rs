//! One `Chain`: the scenarios hand each other one running stack, service and workspace.

mod common;

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use common::{Chain, Service, TestServer, Workspace, desired, extract_remote_dir, service_status};

// The example's published ports and project name are for people. A test
// on a shared host must borrow neither somebody else's ports nor stack.
static PORTS: std::sync::OnceLock<[u16; 2]> = std::sync::OnceLock::new();

fn ports() -> [u16; 2] {
    *PORTS
        .get()
        .expect("the fixture chose both ports before any scenario")
}

struct Fixture<'a> {
    server: &'a TestServer,
    workspace: &'a Workspace,
    name: String,
}

impl Drop for Fixture<'_> {
    fn drop(&mut self) {
        // Exact generated label: even a failed up may have made one container.
        let name = &self.name;
        let _ = self.server.ssh_quiet(&format!(
            "ids=$(docker ps -aq --filter label=com.docker.compose.project={name}); if [ -n \"$ids\" ]; then docker rm -f $ids; fi; docker network rm {name}_default >/dev/null 2>&1; docker image rm {name}-prober >/dev/null 2>&1; true"
        ));
        self.workspace.forget_on_server(self.server);
    }
}

fn isolated_fixture<'a>(server: &'a TestServer, ws: &'a Workspace) -> Fixture<'a> {
    // Host networking sees the Docker host's own ports, including listeners outside Docker.
    let out = server.ssh("docker run --rm --pull=never --network host busybox netstat -lnt");
    assert!(
        out.status.success(),
        "cannot enumerate the fixture host's ports: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let used: std::collections::BTreeSet<u16> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| line.split_whitespace().nth(3))
        .filter_map(|address| address.rsplit(':').next()?.parse().ok())
        .collect();
    let mut held = Vec::new();
    for _ in 0..100 {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        if !used.contains(&port) {
            held.push(listener);
        }
        if held.len() == 2 {
            break;
        }
    }
    assert_eq!(held.len(), 2, "could not reserve two fixture ports");
    let selected = [
        held[0].local_addr().unwrap().port(),
        held[1].local_addr().unwrap().port(),
    ];
    PORTS
        .set(selected)
        .expect("only one service fixture in this process");
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let name = format!("ulak-service-{}-{stamp}", std::process::id());
    let file = ws.project.join("compose.yaml");
    let text = std::fs::read_to_string(&file).unwrap();
    for expected in [
        "name: workspace-demo",
        "127.0.0.1:8080:80",
        "127.0.0.1:18080:80",
    ] {
        assert!(text.contains(expected), "the example changed: {expected}");
    }
    let text = text
        .replace("name: workspace-demo", &format!("name: {name}"))
        .replace(
            "127.0.0.1:8080:80",
            &format!("127.0.0.1:{}:80", selected[0]),
        )
        .replace(
            "127.0.0.1:18080:80",
            &format!("127.0.0.1:{}:80", selected[1]),
        );
    std::fs::write(file, text).unwrap();
    Fixture {
        server,
        workspace: ws,
        name,
    }
}

const CHAIN: &[&str] = &[
    "the intent file follows up and down",
    "a failed up does not claim to be live",
    "a busy port is named, not skipped",
    "the ports come home on their own",
    "saves reach the server",
    "status shows what the service did",
    "an idle service stays idle",
    "a tunnel with nobody behind it says so",
    "the link heals without anyone typing",
    "a key the server will not take is said out loud",
    "a healthy service interrupts nobody",
    "the ports come home right after up",
    "a polite kill closes the tunnels",
    "an ordinary command says the service is gone",
    "status outside a project shows the machine",
    "half-sent files never come home",
    "clean resists, then cleans",
];

const DEMO_PAGE: &str = "BIND-MOUNT-OK";
const LAST_EDIT: &str = "after-a-concurrent-up";

// Double `service::IDLE_RECONCILE` (60 s), so a missed file event's idle tick lands inside.
const SETTLE: u64 = 120;

#[test]
fn phase5_the_service_keeps_the_stack_alive() {
    let Some(server) = TestServer::start() else {
        return;
    };
    server.needs_image("nginx:alpine");
    server.needs_image("alpine:3.20");
    // `commands::clean` falls back to `docker run … busybox` for root-owned bind-mount files.
    server.needs_image("busybox");
    let ws = Workspace::new();
    std::fs::remove_file(ws.project.join("compose.yaml")).unwrap();
    ws.use_demo_fixture();
    let _fixture = isolated_fixture(&server, &ws);
    ws.set_host(&server.alias);
    ws.write("ulak.toml", "[sync]\nprotect = [\"data/\"]\n");

    ws.ulak(&server)
        .args(["docker", "compose", "up", "-d", "--build"])
        .assert()
        .success();
    let out = ws.ulak(&server).arg("sync").output().unwrap();
    let remote_dir = extract_remote_dir(&String::from_utf8_lossy(&out.stderr)).expect("remote dir");

    let mut chain = Chain::new(CHAIN);
    chain.link(|| scenario_intent_follows_up_and_down(&server, &ws));
    chain.link(|| scenario_a_failed_up_does_not_claim_to_be_live(&server));

    // Before the real session, because it needs to hold the one port the
    // demo publishes.
    chain.link(|| scenario_a_busy_port_is_named_not_skipped(&server, &ws));

    {
        let service = Service::start(&ws, &server);
        chain.link(|| scenario_the_ports_come_home_on_their_own(&server, &ws, &service));
        chain.link(|| scenario_saves_reach_the_server(&server, &ws, &service, &remote_dir));
        chain.link(|| scenario_status_shows_what_the_service_did(&server, &ws));
        // Here, and not later: the link is up and the stack untouched,
        // and the scenarios below cut the link, whose backoff probes are
        // not idleness.
        chain.link(|| scenario_an_idle_service_stays_idle(&ws, &service));
        chain.link(|| scenario_a_tunnel_with_nobody_behind_it_says_so(&server, &ws, &service));
        chain.link(|| {
            scenario_the_link_heals_without_anyone_typing(&server, &ws, &service, &remote_dir)
        });
        chain.link(|| {
            scenario_a_key_the_server_will_not_take_is_said_out_loud(&server, &ws, &service)
        });
        chain.link(|| scenario_a_healthy_service_interrupts_nobody(&server, &ws));
        // Last: it takes the stack down under the service and puts it back up before returning.
        chain.link(|| scenario_the_ports_come_home_right_after_up(&server, &ws, &service));
    }
    // Its own services, because it is about how one ENDS — and the
    // session above ends the way the harness ends everything, by SIGKILL.
    chain.link(|| scenario_a_polite_kill_closes_the_tunnels(&server, &ws));
    chain.link(|| scenario_an_ordinary_command_says_the_service_is_gone(&server, &ws));
    chain.link(|| scenario_status_outside_a_project_shows_the_machine(&server, &ws));

    chain.link(|| scenario_half_sent_files_never_come_home(&server, &ws, &remote_dir));
    chain.link(|| scenario_clean_resists_then_cleans(&server, &ws, &remote_dir));
    chain.finish();
}

fn scenario_intent_follows_up_and_down(server: &TestServer, ws: &Workspace) {
    let d = desired(ws).expect("`up -d --build` must have declared an intent");
    assert_eq!(d["schema"], 3);
    assert_eq!(d["live"], true, "up means live: {d}");
    assert_eq!(d["destination"], server.alias);
    assert!(d["identity"].as_str().is_some_and(|name| !name.is_empty()));
    assert!(
        d["workspace_id"].as_str().is_some_and(|id| !id.is_empty()),
        "the sync workspace used by this stack must be pinned: {d}"
    );
    assert!(
        d["workspace_namespace"]
            .as_str()
            .is_some_and(|namespace| !namespace.is_empty()),
        "the client namespace used by this stack must be pinned: {d}"
    );
    let globals = d["argv_globals"].as_array().expect("argv_globals");
    let globals: Vec<&str> = globals.iter().filter_map(|v| v.as_str()).collect();
    assert!(
        globals.iter().any(|g| g.ends_with("compose.yaml")),
        "the compose files must be absolute and named: {globals:?}"
    );
    assert!(
        globals
            .iter()
            .all(|g| !g.starts_with("./") && !g.contains("..")),
        "a relative path only means something next to the cwd it was typed in: {globals:?}"
    );
    assert!(
        !globals.contains(&"up") && !globals.contains(&"-d"),
        "the intent is a state, not a command to replay: {globals:?}"
    );

    ws.ulak(server)
        .args(["docker", "compose", "down"])
        .assert()
        .success();
    let d = desired(ws).expect("intent must survive down");
    assert_eq!(d["live"], false, "down means not live: {d}");

    // Back up for the scenarios that follow.
    ws.ulak(server)
        .args(["docker", "compose", "up", "-d"])
        .assert()
        .success();
    assert_eq!(desired(ws).unwrap()["live"], true);
}

fn scenario_a_failed_up_does_not_claim_to_be_live(server: &TestServer) {
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    ws.write(
        "compose.yaml",
        "services:\n  ghost:\n    image: ulak-no-such-image-v0:missing\n",
    );

    let out = ws
        .ulak(server)
        .args(["docker", "compose", "up", "-d"])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "the fixture image must not exist:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let d = desired(&ws).expect("the intent is written before the command, so it must be there");
    assert_eq!(
        d["live"], false,
        "a failed up must put the flag back where it found it: {d}"
    );

    for id in ws.workspace_ids() {
        server.ssh(&format!("rm -rf {}", ws.remote_workspace_root(&id)));
    }

    let ws = Workspace::new();
    ws.set_host(&server.alias);
    ws.write(
        "compose.yaml",
        "services:\n  idle:\n    image: alpine:3.20\n    command: [\"sleep\", \"600\"]\n",
    );
    // One working command first: with a cold footprint cache `bind` fails before the flag.
    ws.ulak(server)
        .args(["docker", "compose", "config"])
        .assert()
        .success();

    server.break_link();
    let out = ws
        .ulak(server)
        .args(["docker", "compose", "up", "-d"])
        .output()
        .unwrap();
    let d = desired(&ws);
    server.heal_link();

    assert!(
        !out.status.success(),
        "the link was down, so the sync had to fail:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let d = d.expect("the intent is written before the sync, so it must be there");
    assert_eq!(
        d["live"], false,
        "an up that died at the sync left the stack looking live: {d}"
    );

    for id in ws.workspace_ids() {
        server.ssh(&format!("rm -rf {}", ws.remote_workspace_root(&id)));
    }
}

// Without `ExitOnForwardFailure=yes`, ssh skips a forward whose local port is taken and
// exits 0.
fn scenario_a_busy_port_is_named_not_skipped(server: &TestServer, ws: &Workspace) {
    let port = ports()[0];
    let holder = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap_or_else(|e| {
        panic!("this scenario must hold its fixture port {port}: {e}; check: lsof -nP -iTCP:{port} -sTCP:LISTEN")
    });

    let service = Service::start(ws, server);
    let st = service.wait_status(ws, 90, "a tunnel it could not open", |st| {
        st["tunnels"]
            .as_array()
            .is_some_and(|t| t.iter().any(|t| t["port"] == ports()[0]))
    });
    let tunnel = st["tunnels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["port"] == ports()[0])
        .unwrap()
        .clone();
    assert_eq!(
        tunnel["open"], false,
        "a port we could not take must be reported as not open, not omitted: {st}"
    );
    assert!(
        st["note"]
            .as_str()
            .is_some_and(|n| n.contains(&ports()[0].to_string())),
        "status must name the port that did not come home: {st}"
    );
    let said = service.said();
    assert!(
        said.contains(&ports()[0].to_string()) && said.contains("NOT tunneled"),
        "the busy port must be named out loud, not skipped in silence:\n{said}"
    );
    assert!(
        said.contains("lsof"),
        "the user must be told how to find the holder:\n{said}"
    );

    // Only the mixed set (second port open, first taken) can show a held port never reopening;
    // that is why the demo publishes two.
    assert!(
        st["tunnels"].as_array().is_some_and(|t| t
            .iter()
            .any(|t| t["port"] == ports()[1] && t["open"] == true)),
        "this needs the other port OPEN, or it is not the set that was stuck: {st}"
    );
    drop(holder);
    let st = service.wait_status(ws, 90, "the freed port tunneled", |st| {
        st["tunnels"].as_array().is_some_and(|t| {
            t.iter()
                .any(|t| t["port"] == ports()[0] && t["open"] == true)
        })
    });
    assert!(
        st["tunnels"].as_array().is_some_and(|t| t
            .iter()
            .any(|t| t["port"] == ports()[0] && t["open"] == true)),
        "the port was given back and the tunnel never followed: {st}"
    );

    drop(service);
}

fn scenario_the_ports_come_home_on_their_own(
    server: &TestServer,
    ws: &Workspace,
    service: &Service,
) {
    service.wait_status(ws, 120, "an open tunnel on the fixture port", |st| {
        st["tunnels"].as_array().is_some_and(|t| {
            t.iter()
                .any(|t| t["port"] == ports()[0] && t["open"] == true)
        })
    });
    assert_eq!(
        fetch(DEMO_PAGE, Duration::from_secs(30)),
        Some(true),
        "the tunnel never served the demo page:\n{}",
        service.said()
    );
    let st = service_status(ws).unwrap();
    assert_eq!(st["connection"], "up", "{st}");
    let _ = server;
}

fn scenario_saves_reach_the_server(
    server: &TestServer,
    ws: &Workspace,
    service: &Service,
    remote_dir: &str,
) {
    for i in 1..=5 {
        ws.write("site/index.html", &format!("<h1>service-edit-v{i}</h1>"));
        std::thread::sleep(Duration::from_millis(50));
    }
    wait_remote(
        server,
        ws,
        remote_dir,
        "site/index.html",
        "service-edit-v5",
        SETTLE,
        service,
    );

    ws.write("site/.index.html.swp", "<h1>vim-swap-v6</h1>");
    std::fs::rename(
        ws.project.join("site/.index.html.swp"),
        ws.project.join("site/index.html"),
    )
    .unwrap();
    wait_remote(
        server,
        ws,
        remote_dir,
        "site/index.html",
        "vim-swap-v6",
        SETTLE,
        service,
    );

    ws.write("site/index.html.tmp42", "<h1>vscode-tmp-v7</h1>");
    std::fs::rename(
        ws.project.join("site/index.html.tmp42"),
        ws.project.join("site/index.html"),
    )
    .unwrap();
    wait_remote(
        server,
        ws,
        remote_dir,
        "site/index.html",
        "vscode-tmp-v7",
        SETTLE,
        service,
    );

    // Inside site/ because only directories the compose file references are synced.
    ws.write("site/renamed-dir-a/inner.txt", "dir-content");
    wait_remote(
        server,
        ws,
        remote_dir,
        "site/renamed-dir-a/inner.txt",
        "dir-content",
        SETTLE,
        service,
    );
    std::fs::rename(
        ws.project.join("site/renamed-dir-a"),
        ws.project.join("site/renamed-dir-b"),
    )
    .unwrap();
    wait_remote(
        server,
        ws,
        remote_dir,
        "site/renamed-dir-b/inner.txt",
        "dir-content",
        SETTLE,
        service,
    );
    wait_gone(
        server,
        ws,
        &format!("{remote_dir}/site/renamed-dir-a"),
        SETTLE,
        service,
    );

    // The service skips a tick when the lock is held rather than waiting for it.
    ws.ulak(server)
        .args(["docker", "compose", "up", "-d"])
        .assert()
        .success();
    ws.write("site/index.html", "<h1>after-a-concurrent-up</h1>");
    wait_remote(
        server,
        ws,
        remote_dir,
        "site/index.html",
        "after-a-concurrent-up",
        SETTLE,
        service,
    );

    ws.write("site/scratch.txt", "temp");
    wait_remote(
        server,
        ws,
        remote_dir,
        "site/scratch.txt",
        "temp",
        SETTLE,
        service,
    );
    std::fs::remove_file(ws.project.join("site/scratch.txt")).unwrap();
    wait_gone(
        server,
        ws,
        &format!("{remote_dir}/site/scratch.txt"),
        SETTLE,
        service,
    );

    assert!(
        server
            .ssh(&format!("test -d {remote_dir}/data"))
            .status
            .success(),
        "protected data/ vanished while the service was running"
    );
}

fn scenario_status_shows_what_the_service_did(server: &TestServer, ws: &Workspace) {
    let out = ws.ulak(server).arg("status").output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let all = format!("{text}{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "status failed:\n{all}");
    for needle in ["stack", "compose", "web"] {
        assert!(
            text.contains(needle),
            "status must show {needle:?}:\n{text}"
        );
    }
    assert!(
        text.contains("intent") && text.contains("live"),
        "status must say whether this stack is supposed to be up:\n{text}"
    );
    assert!(
        text.contains("service") && text.contains("link up"),
        "status must report what the service sees:\n{text}"
    );
    assert!(
        text.contains("tunnels"),
        "status must list the ports that are home:\n{text}"
    );
    let port = crate::common::service_status(ws)
        .and_then(|st| {
            st["tunnels"]
                .as_array()?
                .iter()
                .find(|t| t["open"] == true)?["port"]
                .as_u64()
        })
        .expect("the service reported an open tunnel");
    assert!(
        text.contains(&format!("localhost:{port}")),
        "status must name the address you can actually connect to:\n{text}"
    );
}

/// What the scenarios above still owe the server — a save, a deletion,
/// the doorbell `status` rang — before the watching starts.
const IDLE_SETTLE: Duration = Duration::from_secs(5);
/// How long the idle service is watched.
const IDLE_WINDOW: Duration = Duration::from_secs(30);
/// How many times it may reconcile in that window. Measured, macOS
/// client against a Linux server (Docker 29.6.2), 30 s windows of the
/// service running by hand over one live stack: 0 or 1 when nothing
/// changed (`service::IDLE_RECONCILE` is 60 s), and 30 or 31 while a
/// file was rewritten or touched 25 times a second — the loop's rate.
/// In this chain: 0, and 30 with the service changed so that every
/// reconcile schedules the next, which no other scenario here noticed.
/// Five leaves room for an event that arrives late and none for a loop.
const IDLE_RECONCILES: usize = 5;
/// How many audit records it may write in that window. Measured on the
/// same runs, and in this chain: 2, both the 15-second probe, which was
/// all a service left idle for 260 s recorded. One window that began
/// right after a `compose restart` and a `doctor` held 8. The looping
/// 0.3.1 wrote 11 MB a minute.
const IDLE_RECORDS: usize = 30;

/// Nothing is saved and nothing is typed, so the service has nothing to
/// do — and has to do nothing.
///
/// 0.3.1 did not. On Linux, inotify reports a file being OPENED and READ
/// (`EventKind::Access`), the service counted those as changes, and its
/// own reconcile reads the project: every pass scheduled the next one,
/// about 25 a second for as long as a stack was up. Every scenario in
/// this file passed throughout, because each of them waits for something
/// to HAPPEN and none of them watched what happens when nothing should.
/// FSEvents reports no reads, so on macOS this is a bound and not a
/// reproduction; the dockerized fixture and CI run it on Linux.
///
/// Reconciles are counted from `status.json`: `last_sync_unix` is
/// stamped by every reconcile that succeeds and by nothing else, so the
/// number of times it moves is the number of seconds one finished in. The
/// audit trail alone cannot count them — measured on this code, a
/// reconcile that finds nothing to send records nothing, and the 25 Hz
/// churn above added one record in 30 s — so it is bounded separately,
/// as the thing the loop used to fill a disk with.
fn scenario_an_idle_service_stays_idle(ws: &Workspace, service: &Service) {
    std::thread::sleep(IDLE_SETTLE);
    let now_ms = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("a clock after 1970")
            .as_millis() as u64
    };
    let last_sync = || service_status(ws).and_then(|st| st["last_sync_unix"].as_u64());

    let st = service_status(ws).expect("the service has reported by now");
    assert_eq!(st["connection"], "up", "idleness needs a live link: {st}");
    let mut seen = vec![last_sync().expect("a reconcile has been reported by now")];
    let from_ms = now_ms();
    let until = Instant::now() + IDLE_WINDOW;
    while Instant::now() < until {
        // The file is replaced by rename, so a read is one whole report
        // or none; ten reads a second cannot miss a one-second stamp.
        if let Some(at) = last_sync()
            && seen.last() != Some(&at)
        {
            seen.push(at);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let records = ws.service_records_between(from_ms, now_ms());
    let reconciles = seen.len() - 1;

    // A window that saw no record at all was not watching a running
    // service: a live stack is probed every 15 s, and the probe is
    // recorded. Without this both bounds below pass on a dead service.
    assert!(
        records >= 1,
        "the service recorded nothing in {IDLE_WINDOW:?}, not even its probe:\n{}",
        service.said()
    );
    assert!(
        reconciles <= IDLE_RECONCILES,
        "an idle service reconciled in {reconciles} different seconds out of {} (at most \
         {IDLE_RECONCILES} allowed) — something schedules a reconcile with nothing changed:\n{}",
        IDLE_WINDOW.as_secs(),
        service.said()
    );
    assert!(
        records <= IDLE_RECORDS,
        "an idle service wrote {records} audit records in {IDLE_WINDOW:?} (at most \
         {IDLE_RECORDS} allowed):\n{}",
        service.said()
    );
}

/// The tunnel report's THIRD state, measured on a real server before it
/// existed: with two published ports and only one service started,
/// `ulak status` listed both as `localhost:PORT → svc`. The dead one
/// accepted a TCP connect in 0.28 ms and dropped it (curl exit 56,
/// HTTP 000, empty body) — correct ssh behaviour, `-L` binds eagerly
/// and dials lazily — and the user went to the server to debug a
/// service they had never started, while the `compose ps` a few lines
/// below showed it missing. One screen, contradicting itself.
///
/// Holding the port early stays right (nothing else keeps it safe until
/// the service starts), so what this pins is the REPORT: open with
/// nobody behind it must not read like open and answering. The demo's
/// portless prober keeps the stack alive while `web` — the only
/// port-publishing service — is stopped, which is the smallest way to
/// produce the state.
fn scenario_a_tunnel_with_nobody_behind_it_says_so(
    server: &TestServer,
    ws: &Workspace,
    service: &Service,
) {
    ws.ulak(server)
        .args(["docker", "compose", "stop", "web"])
        .assert()
        .success();
    let st = service.wait_status(ws, 90, "an open tunnel with no container behind it", |st| {
        st["tunnels"].as_array().is_some_and(|t| {
            t.iter().any(|t| {
                t["port"] == ports()[0] && t["open"] == true && t["service_running"] == false
            })
        })
    });
    // `-L` binds eagerly: the ports must stay held, or 8080 goes to the next local process.
    for port in ports() {
        let t = st["tunnels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["port"] == port)
            .unwrap_or_else(|| panic!("port {port} missing from the report: {st}"));
        assert_eq!(t["open"], true, "{st}");
        assert_eq!(t["service_running"], false, "{st}");
    }

    let out = ws.ulak(server).arg("status").output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "status failed:\n{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("no container is running for it"),
        "a dead service's port must not be listed the way a live one is:\n{text}"
    );

    ws.ulak(server)
        .args(["docker", "compose", "start", "web"])
        .assert()
        .success();
    service.wait_status(ws, 90, "the tunnel answered again", |st| {
        st["tunnels"].as_array().is_some_and(|t| {
            t.iter()
                .any(|t| t["port"] == ports()[0] && t["service_running"] == true)
        })
    });
    assert_eq!(
        fetch(LAST_EDIT, Duration::from_secs(30)),
        Some(true),
        "web is back, so the tunnel it never lost must serve it:\n{}",
        service.said()
    );
}

fn scenario_the_link_heals_without_anyone_typing(
    server: &TestServer,
    ws: &Workspace,
    service: &Service,
    remote_dir: &str,
) {
    // Asserted, not skipped: every earlier scenario served this edit.
    assert_eq!(
        fetch(LAST_EDIT, Duration::from_secs(20)),
        Some(true),
        "the local fixture port is not serving the last edit, so there is no working \
         tunnel here for the link to die under:\n{}",
        service.said()
    );

    server.break_link();
    service.wait_status(ws, 180, "a link it knows is gone", |st| {
        st["connection"] == "down" || st["connection"] == "blocked"
    });
    assert_eq!(
        fetch(LAST_EDIT, Duration::from_secs(2)),
        None,
        "the tunnels must not survive the link they run over:\n{}",
        service.said()
    );

    let healed = Instant::now();
    server.heal_link();
    service.wait_status(ws, 180, "the link back up", |st| st["connection"] == "up");
    let back = fetch(LAST_EDIT, Duration::from_secs(60));
    assert_eq!(
        back,
        Some(true),
        "localhost never came back on its own:\n{}",
        service.said()
    );
    eprintln!(
        "recovery: localhost was back {:?} after the link healed",
        healed.elapsed()
    );

    ws.write("site/index.html", "<h1>after-the-outage</h1>");
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if service_status(ws)
            .and_then(|st| st["last_sync_unix"].as_u64())
            .is_some_and(|t| t > 0)
            && String::from_utf8_lossy(
                &server
                    .ssh(&format!("cat {remote_dir}/site/index.html 2>/dev/null"))
                    .stdout,
            )
            .contains("after-the-outage")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the workspace never caught up after the link healed:\n{}",
            service.said()
        );
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn scenario_a_key_the_server_will_not_take_is_said_out_loud(
    server: &TestServer,
    ws: &Workspace,
    service: &Service,
) {
    server.refuse_keys();
    let st = service.wait_status(ws, 120, "an authentication problem", |st| {
        st["note"].as_str().is_some_and(|n| n.contains("ssh-add"))
    });
    assert_eq!(
        st["connection"], "down",
        "a key the server will not take is a link that is down: {st}"
    );
    let note = st["note"].as_str().unwrap_or_default();
    assert!(
        note.contains("no terminal"),
        "the note has to say WHY the service could not simply ask: {note}"
    );
    assert!(
        service.said().contains("ssh-add"),
        "the service must say it out loud too:\n{}",
        service.said()
    );

    server.heal_link();
    service.wait_status(ws, 180, "the link back up", |st| {
        st["connection"] == "up" && st["note"].is_null()
    });
}

// rsync appends its `--partial-dir` exclude after the footprint's `+ dir/***`, which wins.
fn scenario_half_sent_files_never_come_home(server: &TestServer, ws: &Workspace, remote_dir: &str) {
    server.ssh(&format!(
        "mkdir -p {remote_dir}/site/.ulak-partial && \
         printf 'half-a-file' > {remote_dir}/site/.ulak-partial/big.bin"
    ));
    assert!(
        server
            .ssh(&format!("test -f {remote_dir}/site/.ulak-partial/big.bin"))
            .status
            .success(),
        "fixture did not plant the partial blob"
    );

    ws.ulak(server).arg("sync").assert().success();

    assert!(
        !ws.project.join("site/.ulak-partial").exists(),
        "a half-sent blob came home into the user's repository"
    );
    assert!(
        server
            .ssh(&format!("test -f {remote_dir}/site/.ulak-partial/big.bin"))
            .status
            .success(),
        "the partial dir must be left alone on the server, not swept"
    );
    server.ssh(&format!("rm -rf {remote_dir}/site/.ulak-partial"));
}

fn scenario_clean_resists_then_cleans(server: &TestServer, ws: &Workspace, remote_dir: &str) {
    let out = ws.ulak(server).arg("clean").output().unwrap();
    assert!(!out.status.success(), "clean must refuse while running");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        stderr.contains("ulak docker compose") && stderr.contains(" down"),
        "refusal must point at the exact stack's down command:\n{stderr}"
    );

    ws.ulak(server)
        .args(["docker", "compose", "down", "-v", "--rmi", "local"])
        .assert()
        .success();

    let out = ws.ulak(server).arg("clean").output().unwrap();
    assert!(!out.status.success(), "clean must resist protect paths");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        stderr.contains("protect") || stderr.contains("aborted"),
        "resistance must explain protect:\n{stderr}"
    );

    ws.write("ulak.toml", "[sync]\n");
    ws.ulak(server).arg("clean").assert().success();
    let hash_dir = remote_dir.rsplit_once('/').unwrap().0;
    assert!(
        server
            .ssh(&format!("test ! -e {hash_dir}"))
            .status
            .success(),
        "workspace hash dir must be gone after clean"
    );
}

// Some(true): the server's page; Some(false): something else answered; None: nothing.
fn fetch(needle: &str, within: Duration) -> Option<bool> {
    let deadline = Instant::now() + within;
    loop {
        if let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", ports()[0])) {
            // Short: a tunnel with no far end accepts, then stays silent; waiting climbs backoff.
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n");
            let mut buf = String::new();
            let _ = stream.read_to_string(&mut buf);
            if buf.contains(needle) && buf.contains("200 OK") {
                return Some(true);
            }
            if !buf.is_empty() {
                return Some(false);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn wait_remote(
    server: &TestServer,
    ws: &Workspace,
    remote_dir: &str,
    rel: &str,
    needle: &str,
    secs: u64,
    service: &Service,
) {
    let began = Instant::now();
    let deadline = began + Duration::from_secs(secs);
    loop {
        let out = server.ssh(&format!("cat {remote_dir}/{rel} 2>/dev/null"));
        if String::from_utf8_lossy(&out.stdout).contains(needle) {
            // Under a second means the watcher carried it; over sixty means the idle tick did.
            eprintln!(
                "  {rel} → {needle:?} after {:.1}s",
                began.elapsed().as_secs_f32()
            );
            return;
        }
        let local = std::fs::read_to_string(ws.project.join(rel))
            .unwrap_or_else(|e| format!("<unreadable: {e}>"));
        assert!(
            Instant::now() < deadline,
            "{rel} never contained {needle:?} on the server.\nlocal:  {local:?}\nremote: {:?}\nremote ls: {}\nevery rsync the service ran:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&server.ssh(&format!("ls -la {remote_dir}/site")).stdout),
            ws.rsync_trail(rel),
            service.said()
        );
        std::thread::sleep(Duration::from_millis(400));
    }
}

fn wait_gone(server: &TestServer, ws: &Workspace, path: &str, secs: u64, service: &Service) {
    let local = path
        .rsplit_once("/site/")
        .map(|(_, rel)| ws.project.join("site").join(rel));
    let name = path.rsplit('/').next().unwrap_or(path);
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !server.ssh(&format!("test ! -e {path}")).status.success() {
        assert!(
            Instant::now() < deadline,
            "{path} never disappeared from the server.\nlocally {}: {}\nlocally holds: {}\nserver has: {}\nledger claims it: {}\nrsync legs (dn = pull home, up = push):\n{}\n{}",
            local
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            local
                .as_ref()
                .map(|p| if p.exists() {
                    "STILL THERE — it is being pushed back up"
                } else {
                    "gone"
                })
                .unwrap_or("?"),
            local
                .as_ref()
                .and_then(|p| std::fs::read_dir(p).ok())
                .map(|d| {
                    let names: Vec<String> = d
                        .flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect();
                    if names.is_empty() {
                        "NOTHING — an empty directory".to_string()
                    } else {
                        names.join(", ")
                    }
                })
                .unwrap_or_else(|| "(not a directory)".to_string()),
            String::from_utf8_lossy(&server.ssh(&format!("ls -la {path} 2>&1 | head -8")).stdout),
            ws.workspace_ids()
                .iter()
                .flat_map(|id| {
                    std::fs::read_dir(ws.workspaces_dir().join(id).join("destinations"))
                        .into_iter()
                        .flatten()
                        .flatten()
                        .filter_map(|entry| {
                            std::fs::read_to_string(entry.path().join("ledger")).ok()
                        })
                })
                .any(|t| t.contains(name)),
            ws.rsync_trail(name),
            service.said()
        );
        std::thread::sleep(Duration::from_millis(400));
    }
}

/// `kill <pid>` is how launchd, systemd and a person stop the service,
/// and it reaches that one process: nothing signals the tunnel children
/// the way a terminal's Ctrl-C does.
///
/// Measured against a real server before the fix: the service registered
/// no handler, so SIGTERM ended it with no destructor run, and its
/// `ssh -N -L` child lived on under pid 1 — still holding the local port,
/// still forwarding to a stack nothing maintained — until the next
/// service start swept it. Both polite signals are tried, each on a
/// service of its own, and each has to leave no tunnel process, no pid
/// record and nothing listening.
fn scenario_a_polite_kill_closes_the_tunnels(server: &TestServer, ws: &Workspace) {
    for signal in ["TERM", "INT"] {
        let mut service = Service::start(ws, server);
        // Not `wait_status`: the status file still holds the last
        // session's open tunnel. The pid record is this service's own —
        // the harness clears it when it ends one — and the port has to
        // accept a connection, or there is nothing to prove closed.
        let deadline = Instant::now() + Duration::from_secs(120);
        let tunnels = loop {
            let tunnels = service.tunnel_pids();
            if !tunnels.is_empty()
                && std::net::TcpStream::connect(("127.0.0.1", ports()[0])).is_ok()
            {
                break tunnels;
            }
            assert!(
                Instant::now() < deadline,
                "the service never opened a tunnel to signal it under:\n{}",
                service.said()
            );
            std::thread::sleep(Duration::from_millis(250));
        };
        assert!(
            tunnels.iter().all(|pid| common::pid_alive(*pid)),
            "the service recorded a tunnel child that is not running: {tunnels:?}"
        );

        let status = service.signal_and_wait(signal, 20);
        // The signal's own exit, by return and not by death: a clean 0
        // tells the agent's unit the service was switched off, and a
        // killed one would then stay dead until the next login.
        let expected = if signal == "TERM" { 143 } else { 130 };
        assert_eq!(
            status.code(),
            Some(expected),
            "a service stopped by SIG{signal} exits {expected}, not {status}:\n{}",
            service.said()
        );
        for pid in &tunnels {
            assert!(
                !common::pid_alive(*pid),
                "SIG{signal} ended the service and left its tunnel child {pid} running:\n{}",
                service.said()
            );
        }
        assert_eq!(
            service.tunnel_pids(),
            Vec::<u32>::new(),
            "a tunnel the service closed must not stay on record"
        );
        assert!(
            std::net::TcpStream::connect(("127.0.0.1", ports()[0])).is_err(),
            "port {} is still held on this machine after SIG{signal}",
            ports()[0]
        );
    }
}

/// Silence is the default, and it is the half that decides whether the
/// other half gets read. On an ordinary day — service healthy, link up,
/// stack running — no command may say a word about the service.
fn scenario_a_healthy_service_interrupts_nobody(server: &TestServer, ws: &Workspace) {
    let out = ws
        .ulak(server)
        .args(["docker", "compose", "ps"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    for noise in ["service", "not running", "not been able to reach"] {
        assert!(
            !said.contains(noise),
            "a healthy service must not announce itself on `ps`:\n{said}"
        );
    }
}

fn scenario_an_ordinary_command_says_the_service_is_gone(server: &TestServer, ws: &Workspace) {
    // Removing the heartbeat is what a machine that never started a service looks like.
    let beat = ws.home.join(".local/state/ulak/service/heartbeat.json");
    let _ = std::fs::remove_file(&beat);

    let out = ws
        .ulak(server)
        .args(["docker", "compose", "ps"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains("no ulak service is running"),
        "an ordinary command must say what the service could not do:\n{said}"
    );
    assert!(
        said.contains("ulak service run --foreground") && !said.contains("ulak service install"),
        "and carry the way out a script can take, since nothing here is a terminal:\n{said}"
    );

    ws.ulak(server)
        .args(["docker", "compose", "down"])
        .assert()
        .success();
    let out = ws
        .ulak(server)
        .args(["docker", "compose", "ps"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        !said.contains("no ulak service is running"),
        "nothing is being maintained here, so there is nothing to complain about:\n{said}"
    );

    // The next scenario needs a running stack. Check this `up`'s output: its before-command
    // check reads the declaration `down` left.
    let out = ws
        .ulak(server)
        .args(["docker", "compose", "up", "-d"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "up -d failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        said.contains("no ulak service is running"),
        "the command that creates the expectation must carry the warning:\n{said}"
    );
    assert!(
        said.contains("ulak service run --foreground"),
        "and the way out of it:\n{said}"
    );
    assert!(
        said.matches("no ulak service is running").count() == 1,
        "one command, one sentence — the before- and after-command checks must not both fire:\n{said}"
    );
}

fn scenario_status_outside_a_project_shows_the_machine(server: &TestServer, ws: &Workspace) {
    let out = ws
        .ulak(server)
        .current_dir(&ws.home)
        .arg("status")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "outside a project this is a question, not a mistake:\n{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !text.contains("no compose file found"),
        "it must stop treating 'no project here' as an error:\n{text}"
    );
    assert!(
        text.contains("this machine") && text.contains("stacks"),
        "it must report on the machine:\n{text}"
    );
    assert!(
        text.contains("live"),
        "a stack left up must be visible from outside its own directory:\n{text}"
    );
}

// A scenario, not a `#[test]`: parallel tests here would race for port 8080.
fn scenario_the_ports_come_home_right_after_up(
    server: &TestServer,
    ws: &Workspace,
    service: &Service,
) {
    // `stop` is not `down`: intent stays live with nothing running, so probes slow to 2 min.
    ws.ulak(server)
        .args(["docker", "compose", "stop"])
        .assert()
        .success();
    service.wait_status(ws, 120, "the stack reported down", |st| {
        tunnels_open(st) == 0
    });

    ws.ulak(server)
        .args(["docker", "compose", "start"])
        .assert()
        .success();
    let typed = Instant::now();
    service.wait_status(ws, 90, "the ports coming home again", |st| {
        tunnels_open(st) > 0
    });
    let waited = typed.elapsed();

    assert!(
        waited < Duration::from_secs(30),
        "the ports came home {waited:?} after the stack did — without the doorbell this \
         waits out SILENT_PROBE_EVERY (120 s), which is what the maintainer measured \
         as 82 seconds. Service said:\n{}",
        service.said()
    );
}

fn tunnels_open(st: &serde_json::Value) -> usize {
    st["tunnels"]
        .as_array()
        .map(|ts| ts.iter().filter(|t| t["open"] == true).count())
        .unwrap_or(0)
}
