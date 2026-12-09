mod common;

use std::time::{Duration, Instant};

use common::{TestServer, Workspace, desired};

// Two ConnectTimeout=10 attempts are ~20 s; the offline path must spend none of it.
const OFFLINE: Duration = Duration::from_secs(10);

const IMAGE: &str = "nginx:alpine";

fn unreachable_workspace() -> Workspace {
    let ws = Workspace::new();
    ws.set_host("192.0.2.1");
    ws
}

fn files_under(root: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if let Ok(bytes) = std::fs::read(&path) {
                out.push((path, bytes));
            }
        }
    }
    out.sort();
    out
}

fn both_streams(out: &std::process::Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn forgetting_a_destination_this_checkout_never_declared_says_so_and_stays_local() {
    let ws = unreachable_workspace();
    let started = Instant::now();
    let out = ws
        .ulak_alone()
        .args(["clean", "--forget-destination", "some-dead-server"])
        .output()
        .unwrap();
    let took = started.elapsed();

    assert!(
        took < OFFLINE,
        "the offline forget waited {took:?} — it reached for the server it exists to give up on"
    );
    assert!(
        !out.status.success(),
        "nothing was declared, so nothing can be retired"
    );
    let said = both_streams(&out);
    assert!(
        said.contains("some-dead-server"),
        "the refusal must quote the destination as typed: {said}"
    );
    assert!(
        said.contains("declared no stack at all") || said.contains("declared here:"),
        "a refusal with no next step is the bug, not the fix: {said}"
    );
}

#[test]
fn compose_globals_are_refused_rather_than_ignored_by_the_offline_forget() {
    let ws = unreachable_workspace();
    let out = ws
        .ulak_alone()
        .args([
            "-f",
            "compose.yaml",
            "clean",
            "--forget-destination",
            "some-dead-server",
        ])
        .output()
        .unwrap();

    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        said.contains("would be ignored") && said.contains("compose.yaml"),
        "the refusal must quote the globals it is refusing: {said}"
    );
    assert!(
        said.contains("--forget-destination some-dead-server"),
        "and hand back the command that does work: {said}"
    );
}

#[test]
fn doctor_against_a_server_that_never_answers_still_finishes_its_report() {
    let ws = unreachable_workspace();
    let out = ws.ulak_alone().arg("doctor").output().unwrap();

    let report = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        report.contains("192.0.2.1"),
        "the destination has to be named: {report}"
    );
    assert!(
        report.contains("problem(s)"),
        "doctor must reach its own summary even when the server is gone: {report}"
    );
    assert!(
        report.contains("then rerun: ulak") && report.trim_end().ends_with("doctor"),
        "and end with the rerun line every other doctor run ends with: {report}"
    );
    assert!(
        !report.contains("ok   server         192.0.2.1\n"),
        "an unqualified `ok server` reads as a working connection: {report}"
    );
    assert!(
        report.contains("did not answer") || report.contains("could not be reached"),
        "the server rows must say what happened, not go missing: {report}"
    );
}

#[test]
fn a_declaration_whose_compose_file_is_gone_can_still_be_retired() {
    let ws = unreachable_workspace();
    let checkout = ws.project.canonicalize().unwrap();
    let dir = ws.stacks_dir().join("handwritten");
    std::fs::create_dir_all(&dir).unwrap();
    let declaration = serde_json::json!({
        "schema": 3,
        "live": true,
        "workspace_id": "abc123",
        "workspace_namespace": "client-test",
        "destination": "dead-server",
        "identity": "vanished",
        "cwd": checkout.display().to_string(),
        "argv_globals": ["-f", checkout.join("gone.yaml").display().to_string()],
        "compose_env": {},
        "updated_unix": 1
    });
    std::fs::write(dir.join("desired.json"), declaration.to_string()).unwrap();
    let other = ws.stacks_dir().join("handwritten-too");
    std::fs::create_dir_all(&other).unwrap();
    let mut second = declaration.clone();
    second["workspace_id"] = serde_json::json!("def456");
    second["identity"] = serde_json::json!("vanished-too");
    second["live"] = serde_json::json!(false);
    std::fs::write(other.join("desired.json"), second.to_string()).unwrap();

    let started = Instant::now();
    let out = ws
        .ulak_alone()
        .args(["clean", "--forget-destination", "dead-server"])
        .output()
        .unwrap();
    let took = started.elapsed();
    let said = both_streams(&out);
    assert!(out.status.success(), "{said}");
    assert!(took < OFFLINE, "the offline forget waited {took:?}");
    assert!(
        said.contains("vanished") && said.contains("declared live"),
        "{said}"
    );
    assert!(
        said.contains("vanished-too") && said.contains("already idle"),
        "both workspaces' declarations are retired in one go: {said}"
    );
    assert!(
        !dir.join("desired.json").exists() && !other.join("desired.json").exists(),
        "the declarations are gone even though their Compose file never existed"
    );
}

#[test]
fn clean_documents_the_offline_escape_in_its_own_help() {
    let ws = Workspace::new();
    let out = ws.ulak_alone().args(["clean", "--help"]).output().unwrap();
    let help = String::from_utf8_lossy(&out.stdout).to_string();

    assert!(out.status.success(), "{help}");
    assert!(help.contains("--forget-destination"), "{help}");
    assert!(
        help.contains("SSH_DEST"),
        "it takes the server by name, never a bare --force: {help}"
    );
    for flag in ["--all", "--prune", "--yes"] {
        assert!(help.contains(flag), "{flag} is missing from: {help}");
    }
}

fn declare(
    ws: &Workspace,
    workspace_id: &str,
    destination: &str,
    identity: &str,
    cwd: &std::path::Path,
    files: &[std::path::PathBuf],
    live: bool,
) -> std::path::PathBuf {
    let mut argv = Vec::new();
    for file in files {
        argv.push("-f".to_string());
        argv.push(file.display().to_string());
    }
    argv.push("--project-directory".to_string());
    argv.push(cwd.display().to_string());
    let dir = ws.stacks_dir().join(format!("{identity}-{destination}"));
    std::fs::create_dir_all(&dir).unwrap();
    let declaration = serde_json::json!({
        "schema": 3,
        "live": live,
        "workspace_id": workspace_id,
        "workspace_namespace": "client-test",
        "destination": destination,
        "identity": identity,
        "cwd": cwd.display().to_string(),
        "argv_globals": argv,
        "compose_env": {},
        "updated_unix": 1
    });
    std::fs::write(dir.join("desired.json"), declaration.to_string()).unwrap();
    dir
}

fn plant_receipts(ws: &Workspace, workspace_id: &str) {
    let dir = ws
        .workspaces_dir()
        .join(workspace_id)
        .join("destinations/0123456789abcdef");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("ledger"), b"src/\nsrc/main.rs\n").unwrap();
    std::fs::write(dir.join("synced"), b"1700000000").unwrap();
    std::fs::write(ws.workspaces_dir().join(workspace_id).join("uuid"), b"u-1").unwrap();
}

#[test]
fn forgetting_a_server_everywhere_retires_every_checkout_and_only_that_server() {
    let ws = unreachable_workspace();
    let checkout = ws.project.canonicalize().unwrap();
    let other = checkout.parent().unwrap().join("other-project");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("compose.yaml"), common::TREE_COMPOSE).unwrap();
    let worktree = checkout.parent().unwrap().join("deleted-worktree");
    let compose = |dir: &std::path::Path| vec![dir.join("compose.yaml")];

    let a = declare(
        &ws,
        "abc123",
        "192.0.2.1",
        "shop",
        &checkout,
        &compose(&checkout),
        true,
    );
    std::fs::write(a.join("tunnels.pid"), b"999999\n").unwrap();
    let b = declare(
        &ws,
        "def456",
        "192.0.2.1",
        "blog",
        &other,
        &compose(&other),
        false,
    );
    let c = declare(
        &ws,
        "a1b2c3",
        "192.0.2.1",
        "shop-wt",
        &worktree,
        &compose(&worktree),
        true,
    );
    let kept = declare(
        &ws,
        "abc123",
        "198.51.100.7",
        "shop",
        &checkout,
        &compose(&checkout),
        true,
    );
    plant_receipts(&ws, "abc123");
    plant_receipts(&ws, "a1b2c3");
    let receipts = files_under(&ws.workspaces_dir());

    let outside = ws.home.clone();
    let asked = ws
        .ulak_alone()
        .current_dir(&outside)
        .args(["clean", "--forget-destination", "192.0.2.1", "--all"])
        .output()
        .unwrap();
    let said = both_streams(&asked);
    assert!(
        !asked.status.success(),
        "no terminal and no --yes is a no: {said}"
    );
    assert!(
        said.contains("3 stack declaration(s) on 192.0.2.1")
            && said.contains("shop-wt")
            && said.contains("checkout gone")
            && said.contains(&other.display().to_string()),
        "it lists every checkout before asking: {said}"
    );
    assert!(
        said.contains("nothing was retired")
            && said.contains("ulak clean --forget-destination 192.0.2.1 --all --yes"),
        "{said}"
    );
    for dir in [&a, &b, &c, &kept] {
        assert!(dir.join("desired.json").is_file(), "a no changed {dir:?}");
    }

    let started = Instant::now();
    let out = ws
        .ulak_alone()
        .current_dir(&outside)
        .args([
            "clean",
            "--forget-destination",
            "192.0.2.1",
            "--all",
            "--yes",
        ])
        .output()
        .unwrap();
    let took = started.elapsed();
    let said = both_streams(&out);
    assert!(out.status.success(), "{said}");
    assert!(took < OFFLINE, "the machine-wide forget waited {took:?}");
    assert!(
        said.contains("no longer declared anywhere on this machine")
            && said.contains("not contacted")
            && said.contains("nothing on it was deleted"),
        "{said}"
    );
    assert!(
        said.contains("retired shop from")
            && said.contains("retired shop-wt from")
            && said.contains("retired blog from"),
        "{said}"
    );
    for dir in [&a, &b, &c] {
        assert!(
            !dir.join("desired.json").exists(),
            "{dir:?} was not retired"
        );
    }
    assert_eq!(
        std::fs::read(a.join("tunnels.pid")).unwrap(),
        b"999999\n",
        "the tunnel pid record stays for the orphan sweep"
    );
    assert!(
        kept.join("desired.json").is_file(),
        "another server's declaration from the same checkout stays"
    );
    assert_eq!(
        files_under(&ws.workspaces_dir()),
        receipts,
        "every receipt survives byte for byte"
    );

    let again = ws
        .ulak_alone()
        .current_dir(&outside)
        .args([
            "clean",
            "--forget-destination",
            "192.0.2.1",
            "--all",
            "--yes",
        ])
        .output()
        .unwrap();
    let said = both_streams(&again);
    assert!(!again.status.success(), "{said}");
    assert!(
        said.contains("no stack on this machine is declared on 192.0.2.1")
            && said.contains("declared on: 198.51.100.7"),
        "{said}"
    );
}

#[test]
fn prune_retires_only_declarations_whose_checkout_is_gone() {
    let ws = unreachable_workspace();
    let checkout = ws.project.canonicalize().unwrap();
    let worktree = checkout.parent().unwrap().join("removed-worktree");
    let alive = declare(
        &ws,
        "abc123",
        "192.0.2.1",
        "shop",
        &checkout,
        &[checkout.join("compose.yaml")],
        true,
    );
    let renamed = declare(
        &ws,
        "abc124",
        "192.0.2.1",
        "shop-dev",
        &checkout,
        &[checkout.join("compose.dev.yaml")],
        false,
    );
    let deleted = declare(
        &ws,
        "def456",
        "198.51.100.7",
        "shop-wt",
        &worktree,
        &[worktree.join("compose.yaml")],
        true,
    );
    std::fs::write(deleted.join("tunnels.pid"), b"999999\n").unwrap();
    plant_receipts(&ws, "def456");
    let receipts = files_under(&ws.workspaces_dir());
    let outside = ws.home.clone();

    let asked = ws
        .ulak_alone()
        .current_dir(&outside)
        .args(["clean", "--prune"])
        .output()
        .unwrap();
    let said = both_streams(&asked);
    assert!(
        !asked.status.success(),
        "no terminal and no --yes is a no: {said}"
    );
    assert!(
        said.contains("2 stack declaration(s) whose checkout is gone")
            && said.contains(&format!("{} is gone", worktree.display()))
            && said.contains(&format!(
                "{} is gone",
                checkout.join("compose.dev.yaml").display()
            )),
        "{said}"
    );
    assert!(said.contains("ulak clean --prune --yes"), "{said}");
    assert!(renamed.join("desired.json").is_file() && deleted.join("desired.json").is_file());

    let started = Instant::now();
    let out = ws
        .ulak_alone()
        .current_dir(&outside)
        .args(["clean", "--prune", "--yes"])
        .output()
        .unwrap();
    let took = started.elapsed();
    let said = both_streams(&out);
    assert!(out.status.success(), "{said}");
    assert!(took < OFFLINE, "prune waited {took:?}");
    assert!(
        said.contains("retired 2 stale declaration(s)") && said.contains("no server was contacted"),
        "{said}"
    );
    assert!(
        said.contains("ssh 198.51.100.7 docker compose -p shop-wt down"),
        "a live stack's containers keep running, and the receipt says how to stop them: {said}"
    );
    assert!(!renamed.join("desired.json").exists() && !deleted.join("desired.json").exists());
    assert!(
        alive.join("desired.json").is_file(),
        "an existing checkout is untouched"
    );
    assert_eq!(
        std::fs::read(deleted.join("tunnels.pid")).unwrap(),
        b"999999\n"
    );
    assert_eq!(files_under(&ws.workspaces_dir()), receipts);

    let again = ws
        .ulak_alone()
        .current_dir(&outside)
        .args(["clean", "--prune"])
        .output()
        .unwrap();
    let said = both_streams(&again);
    assert!(
        again.status.success(),
        "nothing to prune is not a failure: {said}"
    );
    assert!(said.contains("nothing to prune"), "{said}");
}

#[test]
fn the_machine_wide_clean_refuses_a_host_a_profile_and_compose_globals() {
    let ws = unreachable_workspace();
    let checkout = ws.project.canonicalize().unwrap();
    let gone = checkout.parent().unwrap().join("gone");
    let dir = declare(&ws, "abc123", "192.0.2.1", "x", &gone, &[], true);
    for (argv, needle) in [
        (
            vec!["--host", "box", "clean", "--prune", "--yes"],
            "run it without --host: ulak clean --prune --yes",
        ),
        (
            vec!["--server-profile", "gpu", "clean", "--prune"],
            "run it without --server-profile: ulak clean --prune",
        ),
        (
            vec![
                "--host",
                "box",
                "clean",
                "--forget-destination",
                "192.0.2.1",
                "--all",
            ],
            "run it without --host: ulak clean --forget-destination 192.0.2.1 --all",
        ),
        (
            vec!["-f", "compose.yaml", "clean", "--prune", "--yes"],
            "run it without them: ulak clean --prune",
        ),
        (
            vec![
                "-f",
                "compose.yaml",
                "clean",
                "--forget-destination",
                "192.0.2.1",
                "--all",
                "--yes",
            ],
            "run it without them: ulak clean --forget-destination 192.0.2.1 --all",
        ),
    ] {
        let out = ws.ulak_alone().args(&argv).output().unwrap();
        let said = both_streams(&out);
        assert!(!out.status.success(), "{argv:?}: {said}");
        assert!(said.contains(needle), "{argv:?}: {said}");
        assert!(
            dir.join("desired.json").is_file(),
            "{argv:?} removed something"
        );
    }
}

#[test]
fn a_declared_server_outranks_the_config_until_it_is_retired_offline() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    server.needs_image(IMAGE);
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    let identity = format!("ulak-e2e-forget-{}", std::process::id());

    // Armed before the first assertion: it restores the alias so `down` reaches the
    // server that has the stack, whatever the test broke.
    struct Down<'a> {
        ws: &'a Workspace,
        server: &'a TestServer,
        identity: &'a str,
    }
    impl Drop for Down<'_> {
        fn drop(&mut self) {
            self.ws.set_host(&self.server.alias);
            self.ws
                .ulak(self.server)
                .args([
                    "docker",
                    "compose",
                    "-p",
                    self.identity,
                    "down",
                    "--remove-orphans",
                    "--volumes",
                ])
                .output()
                .ok();
            self.ws.forget_on_server(self.server);
        }
    }
    let _down = Down {
        ws: &ws,
        server: &server,
        identity: &identity,
    };
    let up = ws
        .ulak(&server)
        .args(["docker", "compose", "-p", &identity, "up", "-d"])
        .output()
        .unwrap();
    assert!(up.status.success(), "up failed:\n{}", both_streams(&up));
    let declared = common::desired_for(&ws, &identity).expect("up declares the stack");
    assert_eq!(declared["live"], true);
    assert_eq!(declared["destination"], server.alias);

    ws.set_host("192.0.2.1");
    let status = ws.ulak(&server).arg("status").output().unwrap();
    let said = both_streams(&status);
    assert!(
        status.status.success(),
        "status followed the config to a dead server instead of the declaration:\n{said}"
    );
    assert!(
        !said.contains("did not answer") && !said.contains("192.0.2.1 true"),
        "status must not have tried 192.0.2.1 at all:\n{said}"
    );
    assert!(
        said.contains(&server.alias) && said.contains("192.0.2.1"),
        "the drift must name both servers:\n{said}"
    );
    assert!(
        said.contains(&format!("--forget-destination {}", server.alias)),
        "the way out must be spelled where the user is stuck:\n{said}"
    );
    assert!(
        said.contains(&format!("env ULAK_HOST={} ulak", server.alias)),
        "a pasted `down` must carry the declared server, or it binds to the config:\n{said}"
    );

    let doctor = ws.ulak(&server).arg("doctor").output().unwrap();
    let report = String::from_utf8_lossy(&doctor.stdout).to_string();
    assert!(
        report.contains("BAD  server") && report.contains("192.0.2.1"),
        "doctor must mark the drifted server row:\n{report}"
    );
    assert!(
        report.contains("connected as"),
        "doctor must still reach the declared server:\n{report}"
    );
    assert!(
        report.contains("problem(s)") && report.contains("--forget-destination"),
        "the summary must carry the drift and its way out:\n{report}"
    );

    let config = ws.ulak_alone().arg("config").output().unwrap();
    let shown = String::from_utf8_lossy(&config.stdout).to_string();
    assert!(
        shown.contains("DECLARED") && shown.contains(&format!("on {}", server.alias)),
        "config must show the declaration beside the host:\n{shown}"
    );

    // Snapshotted after `status` and `doctor`: their pushes write receipts here too.
    let receipts_before = files_under(&ws.workspaces_dir());
    assert!(
        !receipts_before.is_empty(),
        "the accepting control has no workspace claim or receipt to keep"
    );
    let started = Instant::now();
    let forget = ws
        .ulak_alone()
        .args(["clean", "--forget-destination", &server.alias])
        .output()
        .unwrap();
    let took = started.elapsed();
    let said = both_streams(&forget);
    assert!(forget.status.success(), "{said}");
    assert!(
        took < OFFLINE,
        "the offline forget waited {took:?} — it reached for a server"
    );
    assert!(
        said.contains(&identity) && said.contains("declared live"),
        "the receipt names the retired stack and that it was live:\n{said}"
    );
    assert!(
        said.contains("not contacted") && said.contains("nothing on it was deleted"),
        "{said}"
    );

    assert!(
        common::desired_for(&ws, &identity).is_none() && desired(&ws).is_none(),
        "the declaration is gone"
    );
    assert_eq!(
        files_under(&ws.workspaces_dir()),
        receipts_before,
        "every receipt under workspaces/ — the ledger above all — must survive a retirement byte for byte"
    );

    let again = ws
        .ulak_alone()
        .args(["clean", "--forget-destination", &server.alias])
        .output()
        .unwrap();
    assert!(!again.status.success());
    assert!(
        both_streams(&again).contains("declared no stack at all"),
        "{}",
        both_streams(&again)
    );
}

fn running(server: &TestServer, identity: &str) -> usize {
    let out = server.ssh(&format!(
        "docker ps -q --filter label=com.docker.compose.project={identity}"
    ));
    String::from_utf8_lossy(&out.stdout).lines().count()
}

struct Teardown<'a> {
    ws: &'a Workspace,
    server: &'a TestServer,
    identity: &'a str,
    restore: Option<(std::path::PathBuf, std::path::PathBuf)>,
}

impl Drop for Teardown<'_> {
    fn drop(&mut self) {
        if let Some((from, to)) = &self.restore {
            let _ = std::fs::rename(from, to);
        }
        self.ws.set_host(&self.server.alias);
        self.ws
            .ulak(self.server)
            .args([
                "docker",
                "compose",
                "-p",
                self.identity,
                "down",
                "--remove-orphans",
                "--volumes",
            ])
            .output()
            .ok();
        self.ws.forget_on_server(self.server);
    }
}

#[test]
fn a_real_declaration_is_retired_machine_wide_from_outside_the_project() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    server.needs_image(IMAGE);
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    let identity = format!("ulak-e2e-forget-all-{}", std::process::id());
    let _down = Teardown {
        ws: &ws,
        server: &server,
        identity: &identity,
        restore: None,
    };
    let up = ws
        .ulak(&server)
        .args(["docker", "compose", "-p", &identity, "up", "-d"])
        .output()
        .unwrap();
    assert!(up.status.success(), "up failed:\n{}", both_streams(&up));
    assert!(common::desired_for(&ws, &identity).is_some());

    let receipts = files_under(&ws.workspaces_dir());
    assert!(!receipts.is_empty(), "the control has no receipt to keep");
    let started = Instant::now();
    let out = ws
        .ulak_alone()
        .current_dir(&ws.home)
        .args([
            "clean",
            "--forget-destination",
            &server.alias,
            "--all",
            "--yes",
        ])
        .output()
        .unwrap();
    let took = started.elapsed();
    let said = both_streams(&out);
    assert!(out.status.success(), "{said}");
    assert!(took < OFFLINE, "the machine-wide forget waited {took:?}");
    assert!(
        said.contains(&identity) && said.contains("declared live"),
        "{said}"
    );
    assert!(
        common::desired_for(&ws, &identity).is_none(),
        "the declaration is gone"
    );
    assert_eq!(files_under(&ws.workspaces_dir()), receipts);
    assert!(
        running(&server, &identity) > 0,
        "the server was not contacted: the stack is still running there"
    );
}

#[test]
fn a_real_declaration_whose_compose_file_is_gone_is_pruned() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    server.needs_image(IMAGE);
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    let identity = format!("ulak-e2e-prune-{}", std::process::id());
    let compose = ws.project.join("compose.yaml");
    let aside = ws.project.join("compose.yaml.aside");
    let _down = Teardown {
        ws: &ws,
        server: &server,
        identity: &identity,
        restore: Some((aside.clone(), compose.clone())),
    };
    let up = ws
        .ulak(&server)
        .args(["docker", "compose", "-p", &identity, "up", "-d"])
        .output()
        .unwrap();
    assert!(up.status.success(), "up failed:\n{}", both_streams(&up));
    assert!(common::desired_for(&ws, &identity).is_some());

    let none = ws
        .ulak_alone()
        .current_dir(&ws.home)
        .args(["clean", "--prune", "--yes"])
        .output()
        .unwrap();
    assert!(none.status.success(), "{}", both_streams(&none));
    assert!(both_streams(&none).contains("nothing to prune"));
    assert!(common::desired_for(&ws, &identity).is_some());

    std::fs::rename(&compose, &aside).unwrap();
    let receipts = files_under(&ws.workspaces_dir());
    let out = ws
        .ulak_alone()
        .current_dir(&ws.home)
        .args(["clean", "--prune", "--yes"])
        .output()
        .unwrap();
    let said = both_streams(&out);
    assert!(out.status.success(), "{said}");
    assert!(
        said.contains(&identity) && said.contains("compose.yaml is gone"),
        "{said}"
    );
    assert!(common::desired_for(&ws, &identity).is_none());
    assert_eq!(files_under(&ws.workspaces_dir()), receipts);
    assert!(
        running(&server, &identity) > 0,
        "no server was contacted: the stack is still running there"
    );

    let hint = format!("ssh {} docker compose -p {identity} down", server.alias);
    assert!(said.contains(&hint), "{said}");
    let down = server.ssh(&format!("docker compose -p {identity} down"));
    assert!(down.status.success(), "{}", both_streams(&down));
    assert_eq!(
        running(&server, &identity),
        0,
        "the printed command stops it"
    );
}
