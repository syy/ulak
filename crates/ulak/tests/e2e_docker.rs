mod common;

use common::{TestServer, Workspace};

struct RemoteImage<'a> {
    server: &'a TestServer,
    image: String,
}

impl Drop for RemoteImage<'_> {
    fn drop(&mut self) {
        self.server.ssh(&format!(
            "docker image rm -f {} >/dev/null 2>&1 || true",
            self.image
        ));
    }
}

fn compose_free_workspace(server: &TestServer) -> Workspace {
    let ws = Workspace::new();
    std::fs::remove_file(ws.project.join("compose.yaml")).unwrap();
    let init = ws
        .ulak(server)
        .args(["init", &server.alias])
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "Compose-free init failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );
    ws
}

#[test]
fn a_compose_free_project_is_a_workspace_and_its_build_lands_remotely() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = Workspace::new();
    std::fs::remove_file(ws.project.join("compose.yaml")).unwrap();

    ws.ulak(&server)
        .args(["docker", "network", "ls"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("ulak init"));

    let init = ws
        .ulak(&server)
        .args(["init", &server.alias])
        .output()
        .unwrap();
    assert!(
        init.status.success(),
        "Compose-free init failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );
    assert!(
        String::from_utf8_lossy(&init.stderr).contains("no Compose file found"),
        "init should explain the valid Compose-free workspace"
    );
    ws.ulak(&server)
        .arg("doctor")
        .assert()
        .success()
        .stdout(predicates::str::contains("Compose is optional"));

    let info = ws
        .ulak(&server)
        .args(["docker", "info", "--format", "{{.ServerVersion}}"])
        .output()
        .unwrap();
    assert!(
        info.status.success() && !info.stdout.is_empty(),
        "remote docker info failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&info.stdout),
        String::from_utf8_lossy(&info.stderr)
    );

    let image = format!("ulak-direct-build-{}:test", std::process::id());
    let _cleanup = RemoteImage {
        server: &server,
        image: image.clone(),
    };
    ws.write(
        "direct-build/Dockerfile",
        "FROM scratch\nCOPY marker /marker\n",
    );
    ws.write("direct-build/marker", "DIRECT-DOCKER-BUILD\n");

    let out = ws
        .ulak(&server)
        .args(["docker", "build", "-t", &image, "direct-build"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "remote docker build failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        server
            .ssh(&format!("docker image inspect {image} >/dev/null"))
            .status
            .success(),
        "the image was not built on the remote daemon"
    );
    // The fixture's daemon lives in its own container: the image being here would mean
    // the build never travelled.
    assert!(
        !std::process::Command::new("docker")
            .args(["image", "inspect", &image])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false),
        "{image} was built on the LOCAL daemon, so the build never reached the server"
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_build_and_a_narrow_run_keep_one_ledger_over_one_workspace() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    server.needs_image("alpine:3.20");
    let ws = compose_free_workspace(&server);

    let image = format!("ulak-ledger-{}:test", std::process::id());
    let _cleanup = RemoteImage {
        server: &server,
        image: image.clone(),
    };

    ws.write(
        "Dockerfile",
        "FROM alpine:3.20\nCOPY app/keep.txt /keep.txt\n",
    );
    ws.write("app/keep.txt", "APP-KEEP\n");
    ws.write("doomed.txt", "DOOMED\n");

    let out = ws
        .ulak(&server)
        .args(["docker", "build", "-t", &image, "."])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "the first build failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let workspace = the_one_workspace(&ws);
    let remote_root = ws.remote_workspace_root(&workspace);
    assert!(
        on_the_server(&ws, &server, &workspace, "doomed.txt"),
        "the build context never reached the workspace, so nothing below can mean anything"
    );

    // Written straight into the workspace so nothing claimed it; it must survive every
    // deletion below, or the "gone" assertions only prove ulak deletes everything.
    server.ssh(&format!(
        "printf 'MADE-ON-THE-SERVER\\n' > {remote_root}/proj/server-only.txt"
    ));

    // Written after the build and outside `app/`, so only a whole-tree sync could carry it.
    ws.write("outside-the-run.txt", "NOT-THE-RUNS-BUSINESS\n");

    let out = ws
        .ulak(&server)
        .args(["docker", "run", "--rm", "-v", "./app:/app:ro", &image])
        .args(["cat", "/app/keep.txt"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "the narrow run failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "APP-KEEP\n",
        "the container read the wrong machine's app/"
    );
    assert_eq!(
        ws.workspace_ids(),
        vec![workspace.clone()],
        "the build and the run took different workspaces, so neither one's ledger \
         can ever retire the other's files"
    );
    assert!(
        on_the_server(&ws, &server, &workspace, "doomed.txt"),
        "the run's narrow footprint deleted a file it had simply never heard of; \
         the build that is still using it exited 0 and said nothing"
    );
    assert!(
        !on_the_server(&ws, &server, &workspace, "outside-the-run.txt"),
        "`run -v ./app:/app` carried the whole tree, so it is not the narrow route \
         this scenario is about and the assertion above proves nothing"
    );

    std::fs::remove_file(ws.project.join("doomed.txt")).unwrap();
    let out = ws
        .ulak(&server)
        .args(["docker", "build", "-t", &image, "."])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "the second build failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !on_the_server(&ws, &server, &workspace, "doomed.txt"),
        "a file the user deleted is still on the server; the workspace now holds:\n{}",
        String::from_utf8_lossy(&server.ssh(&format!("ls -a {remote_root}/proj")).stdout)
    );
    assert!(
        !ws.project.join("doomed.txt").exists(),
        "the deleted file came home again on the pull, which makes the deletion \
         unrepeatable: the next walk claims it all over again"
    );
    assert!(
        on_the_server(&ws, &server, &workspace, "server-only.txt"),
        "a file ulak never put there was deleted along with the one it did — the \
         ledger is not deciding this, the walk is"
    );

    ws.ulak(&server)
        .args(["docker", "run", "--rm", "-v", "./app:/app:ro", &image])
        .args(["cat", "/app/keep.txt"])
        .assert()
        .success();
    assert!(
        !ws.project.join("doomed.txt").exists(),
        "the run's pull brought the deleted file back"
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_build_anchored_outside_the_root_does_not_wipe_the_run_that_follows_it() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    server.needs_image("alpine:3.20");
    let ws = compose_free_workspace(&server);

    let image = format!("ulak-anchor-{}:test", std::process::id());
    let _cleanup = RemoteImage {
        server: &server,
        image: image.clone(),
    };

    let shared = ws.project.parent().expect("a parent").join("shared");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(
        shared.join("Dockerfile"),
        "FROM alpine:3.20\nCOPY app/keep.txt /keep.txt\n",
    )
    .unwrap();
    ws.write("app/keep.txt", "APP-KEEP\n");
    // Outside the run's footprint: it survives only if the run leaves the build's tree alone.
    ws.write("build-only.txt", "BUILD-ONLY\n");

    let out = ws
        .ulak(&server)
        .args(["docker", "build", "-f", "../shared/Dockerfile"])
        .args(["-t", &image, "."])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "the build with an outside Dockerfile failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let workspace = the_one_workspace(&ws);
    let remote_root = ws.remote_workspace_root(&workspace);

    // No terminal: the shape where `relayout` cannot ask.
    let out = ws
        .ulak(&server)
        .args(["docker", "run", "--rm", "-v", "./app:/app:ro", &image])
        .args(["cat", "/app/keep.txt"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "the run after a build anchored outside the root failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "APP-KEEP\n",
        "the container read the wrong machine's app/"
    );

    assert!(
        anywhere_on_the_server(&ws, &server, &workspace, "build-only.txt"),
        "the run wiped the workspace the build had filled; it now holds:\n{}",
        String::from_utf8_lossy(&server.ssh(&format!("ls -aR {remote_root}")).stdout)
    );

    ws.ulak(&server)
        .args(["docker", "build", "-f", "../shared/Dockerfile"])
        .args(["-t", &image, "."])
        .assert()
        .success();
    assert!(
        anywhere_on_the_server(&ws, &server, &workspace, "build-only.txt"),
        "the second build wiped the workspace again"
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_workspace_the_server_anchored_wider_is_written_down_rather_than_wiped() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    server.needs_image("alpine:3.20");
    let ws = compose_free_workspace(&server);

    let image = format!("ulak-anchor-stale-{}:test", std::process::id());
    let _cleanup = RemoteImage {
        server: &server,
        image: image.clone(),
    };

    let shared = ws.project.parent().expect("a parent").join("shared");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(
        shared.join("Dockerfile"),
        "FROM alpine:3.20\nCOPY app/keep.txt /keep.txt\n",
    )
    .unwrap();
    ws.write("app/keep.txt", "APP-KEEP\n");
    // Outside the run's footprint: it survives only if nothing was re-laid out.
    ws.write("build-only.txt", "BUILD-ONLY\n");

    ws.ulak(&server)
        .args(["docker", "build", "-f", "../shared/Dockerfile"])
        .args(["-t", &image, "."])
        .assert()
        .success();
    let workspace = the_one_workspace(&ws);
    let remote_root = ws.remote_workspace_root(&workspace);
    let anchor_record = ws.workspaces_dir().join(&workspace).join("anchor");
    assert!(
        anchor_record.is_file(),
        "the build must have written the base down for this to be about losing it"
    );
    std::fs::remove_file(&anchor_record).unwrap();

    // No terminal: the shape where `relayout` cannot ask.
    let run = |ws: &common::Workspace| {
        ws.ulak(&server)
            .args(["docker", "run", "--rm", "-v", "./app:/app:ro", &image])
            .args(["cat", "/app/keep.txt"])
            .output()
            .unwrap()
    };

    let out = run(&ws);
    assert!(
        !out.status.success(),
        "a command whose paths are computed against the wrong base must not proceed"
    );
    let said = String::from_utf8_lossy(&out.stderr);
    let flat = said.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat.contains("run the same command again"),
        "the refusal has to name the way out, since there is nothing wrong to repair:\n{said}"
    );
    assert!(
        anywhere_on_the_server(&ws, &server, &workspace, "build-only.txt"),
        "the workspace was emptied for a layout that was already right; it now holds:\n{}",
        String::from_utf8_lossy(&server.ssh(&format!("ls -aR {remote_root}")).stdout)
    );

    let out = run(&ws);
    assert!(
        out.status.success(),
        "the second run still disagreed with the server:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "APP-KEEP\n",
        "the container read the wrong machine's app/"
    );
    assert!(
        anywhere_on_the_server(&ws, &server, &workspace, "build-only.txt"),
        "the run that succeeded emptied the workspace instead"
    );

    ws.forget_on_server(&server);
}

fn the_one_workspace(ws: &Workspace) -> String {
    let ids = ws.workspace_ids();
    assert_eq!(
        ids.len(),
        1,
        "one project directory must be one workspace, and this machine recorded {ids:?}"
    );
    ids.into_iter().next().expect("a workspace was registered")
}

fn on_the_server(ws: &Workspace, server: &TestServer, workspace: &str, rel: &str) -> bool {
    let root = ws.remote_workspace_root(workspace);
    server
        .ssh(&format!("test -e {root}/proj/{rel}"))
        .status
        .success()
}

fn anywhere_on_the_server(
    ws: &Workspace,
    server: &TestServer,
    workspace: &str,
    name: &str,
) -> bool {
    let root = ws.remote_workspace_root(workspace);
    server
        .ssh(&format!("find {root} -name {name} | grep -q ."))
        .status
        .success()
}
