mod common;

use common::{TestServer, Workspace};

fn project(server: &TestServer) -> Workspace {
    server.needs_image("alpine:3.20");
    let ws = Workspace::new();
    ws.write(
        "compose.yaml",
        "services:\n  box:\n    image: alpine:3.20\n    \
         command: [\"sh\", \"-c\", \"sleep 600\"]\n",
    );
    ws.set_host(&server.alias);
    ws
}

#[test]
fn a_bind_source_named_by_compose_run_carries_this_machines_bytes() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    // One workspace per spelling: a shared one leaves `./data` synced by the first, and
    // the second then passes however it read its argv.
    for globals in [vec![], vec!["--progress", "plain"]] {
        let ws = project(&server);
        ws.write("data/marker.txt", "FROM-THIS-MACHINE");

        let out = ws
            .ulak(&server)
            .args(["docker", "compose"])
            .args(&globals)
            .args(["run", "--rm", "-v", "./data:/data:ro", "box"])
            .args(["cat", "/data/marker.txt"])
            .output()
            .unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.status.success(),
            "`compose {globals:?} run -v` failed:\n{said}"
        );
        assert!(
            said.contains("FROM-THIS-MACHINE"),
            "the container was given a directory the SERVER made, not ours \
             (globals: {globals:?}):\n{said}"
        );
        ws.forget_on_server(&server);
    }
}

// Compose writes only the last `-o` file; `first.yml` is never created.
#[test]
fn a_repeated_output_flag_writes_the_last_file_and_spares_the_first() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = project(&server);
    ws.write("first.yml", "MINE-AND-STILL-HERE\n");

    let out = ws
        .ulak(&server)
        .args(["docker", "compose", "config", "-o", "first.yml"])
        .args(["-o", "second.yml"])
        .output()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "`compose config -o -o` failed:\n{said}"
    );

    let first = std::fs::read_to_string(ws.project.join("first.yml")).unwrap();
    assert_eq!(
        first, "MINE-AND-STILL-HERE\n",
        "the overruled -o was renamed over the user's own file:\n{said}"
    );
    let second = std::fs::read_to_string(ws.project.join("second.yml"))
        .expect("the last -o names the file the answer goes in");
    assert!(
        second.contains("alpine:3.20"),
        "the last -o got no model, so the stream went somewhere else:\n{second}"
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        "the model was printed as well as written, so a -o survived:\n{said}"
    );
    ws.forget_on_server(&server);
}

#[test]
fn compose_cp_reads_the_local_end_on_this_machine() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = project(&server);
    ws.write("seed/payload.txt", "SEED-BODY-7");

    let up = ws
        .ulak(&server)
        .args(["docker", "compose", "up", "-d"])
        .output()
        .unwrap();
    assert!(
        up.status.success(),
        "up failed:\n{}{}",
        String::from_utf8_lossy(&up.stdout),
        String::from_utf8_lossy(&up.stderr)
    );

    let out = ws
        .ulak(&server)
        .args([
            "docker",
            "compose",
            "cp",
            "./seed/payload.txt",
            "box:/tmp/payload.txt",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "compose cp failed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let seen = ws
        .ulak(&server)
        .args(["docker", "compose", "exec", "-T", "box"])
        .args(["cat", "/tmp/payload.txt"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&seen.stdout).trim(),
        "SEED-BODY-7",
        "the file that arrived is not the one on this machine:\n{}",
        String::from_utf8_lossy(&seen.stderr)
    );

    ws.ulak(&server)
        .args(["docker", "compose", "down", "--remove-orphans"])
        .output()
        .ok();
    ws.forget_on_server(&server);
}

#[test]
fn a_dockerignore_does_not_narrow_what_a_mount_points_at() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = project(&server);
    // The service must build: `.dockerignore` only narrows a build context, so a bare
    // `image:` service would pass however the pinning goes.
    ws.write(
        "compose.yaml",
        "services:\n  box:\n    build: .\n    \
         command: [\"sh\", \"-c\", \"sleep 600\"]\n",
    );
    ws.write("Dockerfile", "FROM alpine:3.20\n");
    ws.write("data/marker.txt", "PINNED-THROUGH");
    ws.write(".dockerignore", "data\n");

    let out = ws
        .ulak(&server)
        .args([
            "docker",
            "compose",
            "run",
            "--rm",
            "-v",
            "./data:/data:ro",
            "box",
        ])
        .args(["cat", "/data/marker.txt"])
        .output()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "the run failed:\n{said}");
    assert!(
        said.contains("PINNED-THROUGH"),
        "a build's ignore file swallowed the file a mount pointed at:\n{said}"
    );

    ws.forget_on_server(&server);
}
