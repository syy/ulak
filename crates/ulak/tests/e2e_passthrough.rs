mod common;

use std::time::{Duration, Instant};

use common::{Chain, TestServer, Workspace, extract_remote_dir};

const ULAK_RESERVED: &[&str] = &[
    "init", "doctor", "sync", "service", "status", "clean", "docker",
];

// One running stack and workspace identity: splitting these would race.
const CHAIN: &[&str] = &[
    "the five mechanisms all answer from the server",
    "the project identity is deterministic",
    "the manifest holds that identity",
    "exit codes and stdio stream through",
    "a reserved name still has an escape hatch",
    "the audit trail is written",
    "a user's project name reaches every command",
    "an attached project name reaches every command",
    "two projects of the same name do not collide",
];

#[test]
fn phase3_passthrough_identity_audit() {
    let Some(server) = TestServer::start() else {
        return;
    };
    server.needs_image("nginx:alpine");
    server.needs_image("alpine:3.20");
    let ws = Workspace::new();
    std::fs::remove_file(ws.project.join("compose.yaml")).unwrap();
    ws.use_demo_fixture();
    ws.set_host(&server.alias);
    ws.write("ulak.toml", "[sync]\nprotect = [\"data/\"]\n");

    let mut chain = Chain::new(CHAIN);
    let remote_dir = chain.link(|| up_and_probe_all_five_mechanisms(&server, &ws));
    let identity = chain.link(|| identity_is_deterministic(&server, &ws));
    chain.link(|| manifest_holds_identity(&server, &ws, &remote_dir, &identity));
    chain.link(|| exit_codes_and_stdio_stream(&server, &ws));
    chain.link(|| reserved_names_have_escape_hatch(&server, &ws));
    chain.link(|| audit_trail_written(&ws));
    chain.link(|| user_project_name_reaches_every_command(&server));
    chain.link(|| an_attached_project_name_reaches_every_command(&server));
    let ws2 = chain.link(|| same_name_projects_do_not_collide(&server, &identity));
    chain.finish();

    ws.ulak(&server)
        .args(["docker", "compose", "down", "-v", "--rmi", "local"])
        .assert()
        .success();
    ws2.ulak(&server)
        .args(["docker", "compose", "down", "-v", "--rmi", "local"])
        .assert()
        .success();
    for w in [&ws, &ws2] {
        let out = w.ulak(&server).arg("sync").output().unwrap();
        if let Some(dir) = extract_remote_dir(&String::from_utf8_lossy(&out.stderr))
            && let Some((hash_dir, _)) = dir.rsplit_once('/')
        {
            server.ssh(&format!("rm -rf {hash_dir}"));
        }
    }
}

fn up_and_probe_all_five_mechanisms(server: &TestServer, ws: &Workspace) -> String {
    let out = ws
        .ulak(server)
        .args(["docker", "compose", "up", "-d", "--build"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "up -d --build failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // The prober reports once and then idles; poll its logs until the report is in.
    let deadline = Instant::now() + Duration::from_secs(60);
    let logs = loop {
        let out = ws
            .ulak(server)
            .args(["docker", "compose", "logs", "prober"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        if text.contains("5. writable") {
            break text;
        }
        assert!(
            Instant::now() < deadline,
            "prober report never appeared; last logs:\n{text}"
        );
        std::thread::sleep(Duration::from_millis(500));
    };

    for mechanism in [
        "1. env_file (./.env)",
        "2. build context (./app)",
        "3. bind mount (./bind)",
        "4. configs file (./configs)",
    ] {
        let line = logs
            .lines()
            .find(|l| l.contains(mechanism))
            .unwrap_or_else(|| panic!("no line for {mechanism:?} in:\n{logs}"));
        assert!(line.contains("OK"), "mechanism broken: {line}");
    }
    assert!(
        logs.contains("lines"),
        "writable-mount mechanism (5) missing:\n{logs}"
    );
    assert!(
        !logs.contains("BROKEN") && !logs.contains("MISSING "),
        "a mechanism reported broken:\n{logs}"
    );

    let html = ws
        .ulak(server)
        .args([
            "docker",
            "compose",
            "exec",
            "-T",
            "web",
            "cat",
            "/usr/share/nginx/html/index.html",
        ])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&html.stdout).contains("BIND-MOUNT-OK"),
        "bind-mounted site content not visible in the container"
    );

    let out = ws.ulak(server).arg("sync").output().unwrap();
    extract_remote_dir(&String::from_utf8_lossy(&out.stderr)).expect("remote dir")
}

// Nothing local computes `workspace-demo`; only the server's compose config can.
fn identity_is_deterministic(server: &TestServer, _ws: &Workspace) -> String {
    let ls = server.ssh("docker compose ls --all");
    let text = String::from_utf8_lossy(&ls.stdout).to_string();
    let found = text
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .find(|name| *name == "workspace-demo")
        .unwrap_or_else(|| {
            panic!(
                "the fixture declares `name: workspace-demo`; compose ls shows no such \
                 project, so a name of ulak's own overruled the file's:\n{text}"
            )
        });
    found.to_string()
}

fn manifest_holds_identity(server: &TestServer, ws: &Workspace, remote_dir: &str, identity: &str) {
    let hash_dir = remote_dir.rsplit_once('/').unwrap().0;
    let cat = server.ssh(&format!("cat {hash_dir}/manifest.json"));
    let manifest: serde_json::Value =
        serde_json::from_slice(&cat.stdout).expect("manifest is JSON");
    assert_eq!(manifest["identity"].as_str().unwrap(), identity);
    let uuid1 = manifest["uuid"].as_str().unwrap().to_string();
    assert_eq!(uuid1.len(), 36, "uuid must be a v4 uuid");

    ws.ulak(server).arg("sync").assert().success();
    let cat = server.ssh(&format!("cat {hash_dir}/manifest.json"));
    let manifest: serde_json::Value =
        serde_json::from_slice(&cat.stdout).expect("manifest is JSON");
    assert_eq!(manifest["uuid"].as_str().unwrap(), uuid1);
}

// Compose: a bare `down` after `-p chosen up -d` resolves the directory's name instead.
fn user_project_name_reaches_every_command(server: &TestServer) {
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    ws.write(
        "compose.yaml",
        "services:\n  idle:\n    image: alpine:3.20\n    network_mode: \"none\"\n    \
         command: [\"sleep\", \"600\"]\n",
    );
    let chosen = format!("ulak-e2e-chosen-{}", std::process::id());

    ws.ulak(server)
        .args(["docker", "compose", "-p", &chosen, "up", "-d"])
        .assert()
        .success();
    let up = server.ssh(&format!("docker compose -p {chosen} ps -q"));
    assert!(
        !String::from_utf8_lossy(&up.stdout).trim().is_empty(),
        "the user's -p never reached the server"
    );

    let status = ws
        .ulak(server)
        .args(["docker", "compose", "-p", &chosen])
        .arg("ps")
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&status.stdout).to_string();
    assert!(
        shown.contains("idle"),
        "the -p did not reach a read-only command:\n{shown}"
    );

    ws.ulak(server)
        .args(["docker", "compose", "down"])
        .assert()
        .success();
    let after = server.ssh(&format!("docker compose -p {chosen} ps -q"));
    assert!(
        !String::from_utf8_lossy(&after.stdout).trim().is_empty(),
        "a bare `down` stopped a project it was never told the name of — ulak has \
         started remembering a -p again, which docker does not do"
    );

    ws.ulak(server)
        .args(["docker", "compose", "-p", &chosen, "down"])
        .assert()
        .success();
    let after = server.ssh(&format!("docker compose -p {chosen} ps -q"));
    assert!(
        String::from_utf8_lossy(&after.stdout).trim().is_empty(),
        "down reported success while the containers kept running"
    );

    clean_up_workspace(server, &ws);
}

// Its own workspace: the project name decides the workspace identity.
fn an_attached_project_name_reaches_every_command(server: &TestServer) {
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    ws.write(
        "compose.yaml",
        "services:\n  idle:\n    image: alpine:3.20\n    command: [\"sleep\", \"600\"]\n",
    );
    let chosen = format!("ulak-e2e-attached-{}", std::process::id());

    ws.ulak(server)
        .args(["docker", "compose", &format!("-p{chosen}"), "up", "-d"])
        .assert()
        .success();
    let up = server.ssh(&format!("docker compose -p {chosen} ps -q"));
    assert!(
        !String::from_utf8_lossy(&up.stdout).trim().is_empty(),
        "the attached -p never reached the server"
    );

    let ls = ws
        .ulak(server)
        .args(["docker", "compose", &format!("-p{chosen}"), "ps"])
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&ls.stdout).to_string();
    assert!(
        shown.contains("idle"),
        "the attached -p was not captured on a read-only command:\n{shown}"
    );

    ws.ulak(server)
        .args(["docker", "compose", &format!("-p{chosen}"), "down"])
        .assert()
        .success();
    let after = server.ssh(&format!("docker compose -p {chosen} ps -q"));
    assert!(
        String::from_utf8_lossy(&after.stdout).trim().is_empty(),
        "down reported success while the containers kept running"
    );

    clean_up_workspace(server, &ws);
}

fn clean_up_workspace(server: &TestServer, ws: &Workspace) {
    let out = ws.ulak(server).arg("sync").output().unwrap();
    if let Some(dir) = extract_remote_dir(&String::from_utf8_lossy(&out.stderr))
        && let Some((hash_dir, _)) = dir.rsplit_once('/')
    {
        server.ssh(&format!("rm -rf {hash_dir}"));
    }
}

fn exit_codes_and_stdio_stream(server: &TestServer, ws: &Workspace) {
    let out = ws
        .ulak(server)
        .args([
            "docker", "compose", "exec", "-T", "web", "sh", "-c", "exit 7",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(7),
        "compose exit code must pass through"
    );

    ws.ulak(server)
        .args(["docker", "compose", "exec", "-T", "web", "ls", "-p", "/tmp"])
        .assert()
        .success();

    ws.ulak(server)
        .args([
            "docker",
            "compose",
            "exec",
            "-T",
            "web",
            "sh",
            "-c",
            "cat > /tmp/e2e-stdin",
        ])
        .write_stdin("hello-through-the-pipe")
        .assert()
        .success();
    let out = ws
        .ulak(server)
        .args([
            "docker",
            "compose",
            "exec",
            "-T",
            "web",
            "cat",
            "/tmp/e2e-stdin",
        ])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "hello-through-the-pipe"
    );
}

fn reserved_names_have_escape_hatch(server: &TestServer, ws: &Workspace) {
    let help = server.ssh("docker compose --help");
    let text = String::from_utf8_lossy(&help.stdout).to_string();
    let mut compose_commands: Vec<&str> = Vec::new();
    let mut in_section = false;
    for line in text.lines() {
        if line.trim_end().ends_with("Commands:") {
            in_section = true;
        } else if line.trim().is_empty() {
            in_section = false;
        } else if in_section
            && line.starts_with(' ')
            && let Some(word) = line.split_whitespace().next()
        {
            compose_commands.push(word);
        }
    }
    assert!(
        compose_commands.len() > 10,
        "could not parse compose command list from:\n{text}"
    );

    // No reserved word is a Compose subcommand today, so a loop here would run zero times.
    let collisions: Vec<&&str> = compose_commands
        .iter()
        .filter(|c| ULAK_RESERVED.contains(*c))
        .collect();
    assert!(
        collisions.is_empty(),
        "Compose now ships {collisions:?}, which Ulak also uses at its root — add the \
         round trip here and assert that `ulak docker compose <name>` still reaches \
         Compose:\n{text}"
    );

    // `service` is both `ulak service` and Docker's Swarm family; a Swarm refusal or a
    // service table both prove the word reached Docker.
    let out = ws
        .ulak(server)
        .args(["docker", "service", "ls"])
        .output()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let docker_answered = said.contains("swarm")
        || said.contains("Swarm")
        || (out.status.success() && said.contains("REPLICAS") && said.contains("IMAGE"));
    assert!(
        docker_answered,
        "`ulak docker service ls` did not reach Docker's Swarm family — the reserved \
         root word swallowed it:\n{said}"
    );
    assert!(
        !said.contains("service run") && !said.contains("service install"),
        "`ulak docker service ls` was answered by Ulak's OWN service command:\n{said}"
    );
}

// A compose invocation and `ulak docker` hash different roots, so their audit lines
// land in different trails; `read_dir` order is arbitrary.
fn audit_trail_written(ws: &Workspace) {
    let state = ws.home.join(".local/state/ulak");
    let trails: Vec<std::path::PathBuf> = std::fs::read_dir(&state)
        .expect("state dir exists")
        .flatten()
        .map(|e| e.path().join("commands.jsonl"))
        .filter(|p| p.is_file())
        .collect();
    assert!(
        !trails.is_empty(),
        "no workspace under {} wrote a trail at all",
        state.display()
    );
    let mut kinds = std::collections::BTreeSet::new();
    for trail in &trails {
        for line in std::fs::read_to_string(trail).unwrap().lines() {
            let entry: serde_json::Value = serde_json::from_str(line).expect("valid jsonl");
            assert!(entry["ts_unix"].as_u64().is_some());
            kinds.insert(entry["kind"].as_str().unwrap().to_string());
        }
    }
    assert!(
        kinds.contains("ssh"),
        "audit must record ssh commands; {trails:?} hold {kinds:?}"
    );
    assert!(
        kinds.contains("rsync"),
        "audit must record rsync commands; {trails:?} hold {kinds:?}"
    );
}

// Compose keys containers by project name alone: two `api` checkouts share one project.
fn same_name_projects_do_not_collide(server: &TestServer, first_identity: &str) -> Workspace {
    let ws2 = Workspace::new();
    ws2.set_host(&server.alias);
    ws2.write(
        "compose.yaml",
        "services:\n  sleeper:\n    image: alpine:3.20\n    network_mode: \"none\"\n    \
         command: [\"sleep\", \"60\"]\n",
    );
    ws2.ulak(server)
        .args(["docker", "compose", "up", "-d"])
        .assert()
        .success();

    let ls = server.ssh("docker compose ls --all");
    let text = String::from_utf8_lossy(&ls.stdout).to_string();
    assert!(
        text.lines()
            .filter_map(|l| l.split_whitespace().next())
            .any(|n| n == first_identity),
        "the second checkout took over the first one's project:\n{text}"
    );

    let ids: std::collections::BTreeSet<String> = ws2.workspace_ids().into_iter().collect();
    assert!(
        !ids.is_empty(),
        "the second checkout got no workspace of its own"
    );
    ws2
}
