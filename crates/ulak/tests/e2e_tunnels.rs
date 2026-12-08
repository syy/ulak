//! Ports and servers chosen at the command line, against a real server:
//! `ulak docker run -p` tunnels for a foreground container and none for a
//! detached one; the background service's `[forward] remap`, `extra` and
//! `reverse` tunnels and the `ulak status --json` that reports them; and
//! the server picked without a project — `doctor --host` — or by a named
//! `[profiles.<name>]`.
//!
//! Every claim is checked by bytes crossing the tunnel: an HTTP body
//! served by the remote container, or a marker served by THIS machine
//! and read back on the server. A port that merely accepts proves nothing
//! — `ssh -L` binds eagerly and dials lazily.
//!
//! The scenarios share one server (`TestServer::shared`) and run in
//! parallel. That is also why nothing here calls `TestServer::start()`:
//! it sweeps every service this binary started, including a sibling's.
//! Containers, Compose projects and ports are each scenario's own; ports
//! are chosen free on BOTH machines, and containers publish on the
//! server's loopback only, because a bare `-p 8080:80` on a real host is
//! a public port for as long as the test runs.

mod common;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::{ChildGuard, Service, TestServer, Workspace};

/// Seeded in CI; it serves HTTP (`httpd`) and fetches it (`wget`).
const IMAGE: &str = "busybox";

// ─── the scenarios ──────────────────────────────────────────────────

/// A foreground `docker run -p` is tunnelled for as long as the container
/// holds the terminal: the page the REMOTE container serves answers on
/// this machine's port, and the tunnel closes when the container ends.
#[test]
fn a_foreground_run_brings_its_published_port_home_until_the_container_exits() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    server.needs_image(IMAGE);
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    let [port] = free_ports(&server);
    let name = unique("fg");
    let _gone = Remote::containers(&server, vec![name.clone()]);
    let marker = format!("FOREGROUND-{name}");
    let log = ws.home.join("../run.log");

    let child = ws
        .ulak_raw(&server)
        .args(["docker", "run", "--rm", "--name", &name, "-p"])
        .arg(format!("127.0.0.1:{port}:8080"))
        .args([IMAGE, "sh", "-c"])
        .arg(httpd_serving(&marker, "8080"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .expect("spawn ulak docker run");
    let mut child = ChildGuard(child);
    let said = || std::fs::read_to_string(&log).unwrap_or_default();

    let body = http_get(port, Duration::from_secs(90));
    assert!(
        body.as_deref()
            .is_some_and(|b| b.contains("200 OK") && b.contains(&marker)),
        "localhost:{port} never served the container's page; got {body:?}\nulak said:\n{}",
        said()
    );
    assert!(
        said().contains(&format!("forwarding localhost:{port} → 127.0.0.1:{port}")),
        "the tunnel is announced on stderr:\n{}",
        said()
    );

    // The container ends on the server; the run, and its tunnel, end too.
    must(
        &server.ssh(&format!("docker rm -f {name}")),
        "stopping the container",
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if child.0.try_wait().unwrap().is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "ulak docker run outlived its container:\n{}",
            said()
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(
        TcpStream::connect(("127.0.0.1", port)).is_err(),
        "localhost:{port} is still held after the container exited:\n{}",
        said()
    );
}

/// A detached run returns at once, so there is nothing to hold a tunnel
/// open: stdout is the container id and nothing else (scripts capture
/// it), stderr says why the port stays on the server, and no local port
/// is bound.
#[test]
fn a_detached_run_prints_only_the_container_id_and_says_its_ports_stay_on_the_server() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    server.needs_image(IMAGE);
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    let [port] = free_ports(&server);
    let name = unique("bg");
    let _gone = Remote::containers(&server, vec![name.clone()]);

    let out = ws
        .ulak(&server)
        .args(["docker", "run", "-d", "--rm", "--name", &name, "-p"])
        .arg(format!("127.0.0.1:{port}:8080"))
        .args([IMAGE, "sleep", "300"])
        .output()
        .unwrap();
    let stdout = must(&out, "ulak docker run -d");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let id = stdout
        .strip_suffix('\n')
        .expect("the id ends with one newline");
    assert!(
        id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "stdout must be exactly the container id, got {stdout:?}"
    );
    assert_eq!(
        must(
            &server.ssh(&format!("docker inspect -f '{{{{.Id}}}}' {name}")),
            "inspecting the container"
        )
        .trim(),
        id,
        "the id printed is the container's"
    );
    assert!(
        stderr
            .contains("a detached run returns at once, so its published ports stay on the server"),
        "stderr says why nothing was tunnelled:\n{stderr}"
    );
    assert!(
        TcpStream::connect(("127.0.0.1", port)).is_err(),
        "a detached run must not leave a local port bound"
    );
}

/// The background service's three kinds of tunnel, each proven by bytes:
/// a remapped published port serves the stack's page on another local
/// number; an `extra` port reaches a `network_mode: host` listener
/// Compose never reports; and a `reverse` port lets the SERVER read a
/// marker served by this machine. `ulak status --json` then reports all
/// three with the fields `docs/env.md` documents.
#[test]
fn the_service_opens_remapped_extra_and_reverse_tunnels_and_status_json_reports_them() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    server.needs_image(IMAGE);
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    let [published, remapped, host_port, extra_local, reverse_remote] = free_ports(&server);
    let project = unique("stack");
    let reverse_marker = format!("ULAK-REVERSE-OK-{project}");
    let web_marker = format!("WEB-{project}");
    let side_marker = format!("EXTRA-{project}");

    // What the reverse tunnel reaches: a listener on THIS machine.
    let answering = Answering::start(&reverse_marker);
    let reverse_local = answering.port;

    ws.write(
        "compose.yaml",
        &format!(
            "name: {project}\n\
             services:\n\
             \x20 web:\n\
             \x20   image: {IMAGE}\n\
             \x20   command: [\"sh\", \"-c\", {web}]\n\
             \x20   ports:\n\
             \x20     - \"127.0.0.1:{published}:8080\"\n\
             \x20 side:\n\
             \x20   image: {IMAGE}\n\
             \x20   network_mode: host\n\
             \x20   command: [\"sh\", \"-c\", {side}]\n",
            web = yaml_str(&httpd_serving(&web_marker, "8080")),
            side = yaml_str(&httpd_serving(
                &side_marker,
                &format!("127.0.0.1:{host_port}")
            )),
        ),
    );
    ws.write(
        "ulak.toml",
        &format!(
            "[forward]\n\
             remap = {{ \"{published}\" = {remapped} }}\n\
             extra = [\"{extra_local}:{host_port}\"]\n\
             reverse = [\"{reverse_remote}:{reverse_local}\"]\n"
        ),
    );

    // Declared before the service so it drops AFTER it: the service's
    // tunnels close first, then the stack and the workspace go.
    let _stack = Remote::project(&server, &ws, &project);
    let up = ws
        .ulak(&server)
        .args(["docker", "compose", "up", "-d"])
        .output()
        .unwrap();
    must(&up, "ulak docker compose up -d");
    let service = Service::start(&ws, &server);

    service.wait_status(
        &ws,
        120,
        "the remapped, extra and reverse tunnels open",
        |st| {
            let tunnel = |port: u16, remote: u16| {
                st["tunnels"].as_array().is_some_and(|ts| {
                    ts.iter().any(|t| {
                        t["port"] == port && t["remote_port"] == remote && t["open"] == true
                    })
                })
            };
            let reversed = st["reverse"].as_array().is_some_and(|rs| {
                rs.iter().any(|r| {
                    r["remote_port"] == reverse_remote
                        && r["local_port"] == reverse_local
                        && r["open"] == true
                })
            });
            tunnel(remapped, published) && tunnel(extra_local, host_port) && reversed
        },
    );

    // Remap: the stack's page, on the REMAPPED local port.
    let body = http_get(remapped, Duration::from_secs(60));
    assert!(
        body.as_deref().is_some_and(|b| b.contains(&web_marker)),
        "localhost:{remapped} never served the remapped web page; got {body:?}\n{}",
        service.said()
    );
    // Extra: a host-network listener Compose does not report.
    let body = http_get(extra_local, Duration::from_secs(60));
    assert!(
        body.as_deref().is_some_and(|b| b.contains(&side_marker)),
        "localhost:{extra_local} never reached the server's 127.0.0.1:{host_port}; got {body:?}\n{}",
        service.said()
    );
    // Reverse: the server's loopback reaches this machine's listener.
    let fetched = server_fetch(
        &server,
        reverse_remote,
        &reverse_marker,
        Duration::from_secs(60),
    );
    assert!(
        fetched.contains(&reverse_marker),
        "the server's 127.0.0.1:{reverse_remote} never reached this machine's listener; \
         last answer: {fetched:?}\n{}",
        service.said()
    );
    assert!(
        answering.served.load(Ordering::SeqCst),
        "the marker came back without this machine's listener answering"
    );

    // The user-facing report of the same three.
    let out = ws
        .ulak(&server)
        .args(["status", "--json"])
        .output()
        .unwrap();
    let text = must(&out, "ulak status --json");
    let json: serde_json::Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("status --json is not JSON ({e}):\n{text}"));
    let stack = json["stacks"]
        .as_array()
        .and_then(|s| s.iter().find(|s| s["identity"] == project.as_str()))
        .unwrap_or_else(|| panic!("status --json lists no stack {project}:\n{json:#}"));
    assert_eq!(stack["live"], true, "{stack:#}");
    let tunnels = stack["tunnels"].as_array().expect("tunnels is a list");
    let web = tunnels
        .iter()
        .find(|t| t["local_port"] == remapped)
        .unwrap_or_else(|| panic!("no remapped tunnel:\n{stack:#}"));
    assert_eq!(web["remote_port"], published, "{web:#}");
    assert_eq!(web["service"], "web", "{web:#}");
    assert_eq!(web["open"], true, "{web:#}");
    assert!(
        web.get("extra").is_none(),
        "only extras carry `extra`: {web:#}"
    );
    let extra = tunnels
        .iter()
        .find(|t| t["local_port"] == extra_local)
        .unwrap_or_else(|| panic!("no extra tunnel:\n{stack:#}"));
    assert_eq!(extra["remote_port"], host_port, "{extra:#}");
    assert_eq!(extra["extra"], true, "{extra:#}");
    assert_eq!(extra["service"], "", "{extra:#}");
    assert_eq!(extra["open"], true, "{extra:#}");
    assert!(extra["service_running"].is_null(), "{extra:#}");
    let reverse = stack["reverse"].as_array().expect("reverse is a list");
    assert_eq!(
        reverse,
        &vec![serde_json::json!({
            "remote_port": reverse_remote,
            "local_port": reverse_local,
            "open": true,
        })],
        "{stack:#}"
    );
    drop(service);
}

/// `doctor --host` checks a server with no project at all: run from an
/// empty directory, it reports a server-only document whose Docker check
/// passed on that very server.
#[test]
fn doctor_with_a_host_outside_any_project_checks_only_that_server() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = Workspace::new();
    let nowhere = tempfile::TempDir::new().unwrap();
    let out = ws
        .ulak(&server)
        .current_dir(nowhere.path())
        .args(["doctor", "--host", &server.alias, "--json"])
        .output()
        .unwrap();
    let text = must(&out, "ulak doctor --host --json");
    let json: serde_json::Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("doctor --json is not JSON ({e}):\n{text}"));
    assert_eq!(json["kind"], "server", "{json:#}");
    assert_eq!(json["ok"], true, "{json:#}");
    let checks = json["checks"].as_array().expect("checks is a list");
    let docker = checks
        .iter()
        .find(|c| c["id"] == "server.docker")
        .unwrap_or_else(|| panic!("no server.docker check:\n{json:#}"));
    assert_eq!(docker["status"], "pass", "{docker:#}");
    let ssh = checks
        .iter()
        .find(|c| c["id"] == "server.ssh")
        .unwrap_or_else(|| panic!("no server.ssh check:\n{json:#}"));
    assert_eq!(ssh["status"], "pass", "{ssh:#}");
    // Only this machine and the server: a project's doctor adds a
    // `compose` section, which nothing here may have read.
    for check in checks {
        assert!(
            check["section"] == "local" || check["section"] == "server",
            "a server-only doctor checked something else: {check:#}"
        );
    }
}

/// A named profile is the ONLY place this project's server is written, so
/// a command that reaches it proves the profile was applied — and the same
/// command without it, or with an undefined name, is refused.
#[test]
fn a_server_profile_names_the_server_and_config_json_reports_it() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = Workspace::new();
    // Deliberately no `set_host`: the profile is the only host there is.
    ws.write(
        "ulak.toml",
        &format!("[profiles.alt]\nhost = \"{}\"\n", server.alias),
    );

    let out = ws
        .ulak(&server)
        .args(["--server-profile", "alt", "docker", "ps"])
        .output()
        .unwrap();
    let listing = must(&out, "ulak --server-profile alt docker ps");
    assert!(
        listing.starts_with("CONTAINER ID"),
        "the server's own `docker ps` answered:\n{listing}"
    );

    let without = ws.ulak(&server).args(["docker", "ps"]).output().unwrap();
    let said = String::from_utf8_lossy(&without.stderr);
    assert!(
        !without.status.success() && said.contains("no server is configured for this workspace"),
        "with no profile there is no host, and `docker ps` must not run anywhere:\n{said}"
    );
    let unknown = ws
        .ulak(&server)
        .args(["--server-profile", "nope", "docker", "ps"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&unknown.stderr);
    assert!(
        !unknown.status.success(),
        "an undefined profile ran:\n{said}"
    );
    assert!(
        said.contains("nope") && said.contains("alt"),
        "the refusal names the profile and lists the ones that exist:\n{said}"
    );

    let out = ws
        .ulak(&server)
        .args(["--server-profile", "alt", "config", "--json"])
        .output()
        .unwrap();
    let text = must(&out, "ulak --server-profile alt config --json");
    let json: serde_json::Value = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("config --json is not JSON ({e}):\n{text}"));
    assert_eq!(
        json["profiles"]["defined"],
        serde_json::json!(["alt"]),
        "{json:#}"
    );
    let active = &json["profiles"]["active"];
    assert_eq!(active["name"], "alt", "{json:#}");
    assert_eq!(active["from"], "--server-profile", "{json:#}");
    assert_eq!(active["found"], true, "{json:#}");
    let host = json["settings"]
        .as_array()
        .and_then(|s| s.iter().find(|s| s["key"] == "host"))
        .unwrap_or_else(|| panic!("no host setting:\n{json:#}"));
    assert_eq!(host["value"], server.alias.as_str(), "{host:#}");
    assert_eq!(host["profile"], "alt", "{host:#}");
}

// ─── helpers ────────────────────────────────────────────────────────

/// `N` distinct ports free on this machine AND absent from the server's
/// listeners, so a tunnel's either end can take any of them. The same
/// method as `e2e_service`'s fixture: the server is asked through a
/// host-network container, which sees the Docker host's own listeners on
/// both backends.
fn free_ports<const N: usize>(server: &TestServer) -> [u16; N] {
    let out = server.ssh(&format!(
        "docker run --rm --pull=never --network host {IMAGE} netstat -lnt"
    ));
    let listing = must(&out, "listing the server's ports");
    let used: std::collections::BTreeSet<u16> = listing
        .lines()
        .filter_map(|line| line.split_whitespace().nth(3))
        .filter_map(|address| address.rsplit(':').next()?.parse().ok())
        .collect();
    // Held together until all N are chosen, so the OS cannot hand one
    // out twice; released on return, just before the caller uses them.
    let mut held = Vec::new();
    for _ in 0..200 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        if !used.contains(&listener.local_addr().unwrap().port()) {
            held.push(listener);
        }
        if held.len() == N {
            break;
        }
    }
    assert_eq!(held.len(), N, "could not find {N} ports free on both ends");
    std::array::from_fn(|i| held[i].local_addr().unwrap().port())
}

/// A name no other scenario on this shared server can be using.
fn unique(what: &str) -> String {
    use std::sync::atomic::AtomicU32;
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
        % 1_000_000_000;
    format!(
        "ulak-e2e-tun-{what}-{}-{stamp}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// A busybox shell line that serves `marker` as `/` on `listen`
/// (`PORT` or `IP:PORT`) in the foreground.
fn httpd_serving(marker: &str, listen: &str) -> String {
    format!("mkdir -p /w && echo {marker} > /w/index.html && exec httpd -f -p {listen} -h /w")
}

/// A YAML double-quoted scalar.
fn yaml_str(raw: &str) -> String {
    format!("\"{}\"", raw.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `GET /` on this machine's `port`, retried until something answers
/// with a body; `None` if nothing did in time.
fn http_get(port: u16, within: Duration) -> Option<String> {
    let deadline = Instant::now() + within;
    loop {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n");
            let mut buf = String::new();
            let _ = stream.read_to_string(&mut buf);
            if buf.contains("200 OK") {
                return Some(buf);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// `GET /` on the SERVER's `127.0.0.1:port`, from a host-network helper
/// so neither backend has to ship a client of its own. Retried until the
/// body holds `want`; returns the last answer either way.
fn server_fetch(server: &TestServer, port: u16, want: &str, within: Duration) -> String {
    let deadline = Instant::now() + within;
    loop {
        let out = server.ssh(&format!(
            "docker run --rm --pull=never --network host {IMAGE} \
             wget -q -T 5 -O - http://127.0.0.1:{port}/ 2>&1"
        ));
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        if said.contains(want) || Instant::now() >= deadline {
            return said;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// A local HTTP listener that answers every request with `marker`, for
/// the reverse tunnel to reach. Stops with the scenario.
struct Answering {
    port: u16,
    served: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Answering {
    fn start(marker: &str) -> Answering {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let response = format!(
            "HTTP/1.0 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{marker}",
            marker.len()
        );
        let thread = {
            let served = served.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let mut buf = [0u8; 1024];
                            let _ = stream.read(&mut buf);
                            if stream.write_all(response.as_bytes()).is_ok() {
                                served.store(true, Ordering::SeqCst);
                            }
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(50)),
                    }
                }
            })
        };
        Answering {
            port,
            served,
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Answering {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What a scenario made on the server, removed however it ends.
struct Remote<'a> {
    server: &'a TestServer,
    containers: Vec<String>,
    project: Option<(String, &'a Workspace)>,
}

impl<'a> Remote<'a> {
    fn containers(server: &'a TestServer, containers: Vec<String>) -> Remote<'a> {
        Remote {
            server,
            containers,
            project: None,
        }
    }

    fn project(server: &'a TestServer, ws: &'a Workspace, name: &str) -> Remote<'a> {
        Remote {
            server,
            containers: Vec::new(),
            project: Some((name.to_string(), ws)),
        }
    }
}

impl Drop for Remote<'_> {
    fn drop(&mut self) {
        for name in &self.containers {
            let _ = self
                .server
                .ssh_quiet(&format!("docker rm -f {name} >/dev/null 2>&1 || true"));
        }
        if let Some((name, ws)) = &self.project {
            let _ = self.server.ssh_quiet(&format!(
                "ids=$(docker ps -aq --filter label=com.docker.compose.project={name}); \
                 if [ -n \"$ids\" ]; then docker rm -f $ids >/dev/null 2>&1; fi; \
                 docker network rm {name}_default >/dev/null 2>&1; true"
            ));
            ws.forget_on_server(self.server);
        }
    }
}

fn must(out: &Output, what: &str) -> String {
    assert!(
        out.status.success(),
        "{what} failed with {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}
