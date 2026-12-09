mod common;

use std::process::Output;

use common::{TestServer, Workspace, extract_remote_dir};

// No `# syntax=` line: that would pull a frontend image from a registry.
const IMAGE: &str = "busybox";

struct Remote<'a> {
    server: &'a TestServer,
    ws: &'a Workspace,
    image: Option<String>,
}

impl Drop for Remote<'_> {
    fn drop(&mut self) {
        if let Some(image) = &self.image {
            let _ = self
                .server
                .ssh_quiet(&format!("docker image rm -f {image} >/dev/null 2>&1; true"));
        }
        self.ws.forget_on_server(self.server);
    }
}

#[test]
fn keep_local_and_keep_remote_settle_each_named_conflict_in_its_own_direction() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    let _gone = Remote {
        server: &server,
        ws: &ws,
        image: None,
    };
    ws.write("a.txt", "agreed-a\n");
    ws.write("b.txt", "agreed-b\n");
    ws.write("c.txt", "never-conflicted\n");
    let first = sync(&ws, &server, &[]);
    let said = must_say(&first, "the first sync");
    let remote_dir = extract_remote_dir(&said).expect("sync reports its remote directory");
    assert_eq!(server_copy(&server, &remote_dir, "a.txt"), "agreed-a\n");
    assert_eq!(server_copy(&server, &remote_dir, "b.txt"), "agreed-b\n");

    ws.write("a.txt", "local-a\n");
    ws.write("b.txt", "local-b\n");
    must_say(
        &server.ssh(&format!(
            "printf 'remote-a\\n' > {remote_dir}/a.txt && printf 'remote-b\\n' > {remote_dir}/b.txt"
        )),
        "editing both files on the server",
    );

    let held = sync(&ws, &server, &[]);
    let said = must_say(&held, "the sync that meets the conflicts");
    for p in ["a.txt", "b.txt"] {
        assert!(
            said.contains(&format!("sync conflict: {p} — both copies are preserved")),
            "the conflict in {p} is named:\n{said}"
        );
    }
    assert_both_ends(
        &ws,
        &server,
        &remote_dir,
        "a.txt",
        "local-a\n",
        "remote-a\n",
    );
    assert_both_ends(
        &ws,
        &server,
        &remote_dir,
        "b.txt",
        "local-b\n",
        "remote-b\n",
    );

    // Refused as a whole: c.txt is agreed on both ends, so it is in no conflict.
    let refused = sync(
        &ws,
        &server,
        &["--keep-local", "a.txt", "--keep-local", "c.txt"],
    );
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success(),
        "a name in no conflict must refuse the command:\n{said}"
    );
    assert!(
        said.contains("--keep-local c.txt: both copies already agree"),
        "the refusal names the file and the reason:\n{said}"
    );
    assert_both_ends(
        &ws,
        &server,
        &remote_dir,
        "a.txt",
        "local-a\n",
        "remote-a\n",
    );

    let settled = sync(
        &ws,
        &server,
        &["--keep-local", "a.txt", "--keep-remote", "b.txt"],
    );
    let said = must_say(&settled, "sync --keep-local a.txt --keep-remote b.txt");
    assert!(
        said.contains("a.txt: conflict resolved — kept this machine's copy"),
        "{said}"
    );
    assert!(
        said.contains("b.txt: conflict resolved — kept the server's copy"),
        "{said}"
    );
    assert_both_ends(&ws, &server, &remote_dir, "a.txt", "local-a\n", "local-a\n");
    assert_both_ends(
        &ws,
        &server,
        &remote_dir,
        "b.txt",
        "remote-b\n",
        "remote-b\n",
    );

    let clean = sync(&ws, &server, &[]);
    let said = must_say(&clean, "the sync after settling");
    assert!(
        !said.contains("sync conflict"),
        "nothing is held now:\n{said}"
    );
    ws.write("b.txt", "after-settling\n");
    must_say(&sync(&ws, &server, &[]), "a sync of a settled file");
    assert_eq!(
        server_copy(&server, &remote_dir, "b.txt"),
        "after-settling\n",
        "a settled file travels again"
    );
}

fn sync(ws: &Workspace, server: &TestServer, args: &[&str]) -> Output {
    ws.ulak(server).arg("sync").args(args).output().unwrap()
}

fn must_say(out: &Output, what: &str) -> String {
    assert!(
        out.status.success(),
        "{what} failed with {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn server_copy(server: &TestServer, remote_dir: &str, rel: &str) -> String {
    let out = server.ssh(&format!("cat {remote_dir}/{rel}"));
    assert!(out.status.success(), "{rel} is not on the server");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn assert_both_ends(
    ws: &Workspace,
    server: &TestServer,
    remote_dir: &str,
    rel: &str,
    local: &str,
    server_side: &str,
) {
    assert_eq!(
        std::fs::read_to_string(ws.project.join(rel)).unwrap(),
        local,
        "{rel} on this machine"
    );
    assert_eq!(
        server_copy(server, remote_dir, rel),
        server_side,
        "{rel} on the server"
    );
}

#[test]
fn a_sibling_additional_context_reaches_the_build_and_a_watch_path_travels() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    server.needs_image(IMAGE);
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    let project = format!(
        "ulak-e2e-watch-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
            % 1_000_000_000
    );
    let image = format!("{project}-app");
    let _gone = Remote {
        server: &server,
        ws: &ws,
        image: Some(image.clone()),
    };

    let sibling = ws.project.parent().unwrap().join("shared");
    std::fs::create_dir_all(&sibling).unwrap();
    std::fs::write(
        sibling.join("marker.txt"),
        format!("from-the-sibling-{project}\n"),
    )
    .unwrap();
    ws.write(
        "compose.yaml",
        &format!(
            "name: {project}\n\
             services:\n\
             \x20 app:\n\
             \x20   image: {image}\n\
             \x20   build:\n\
             \x20     context: ./app\n\
             \x20     additional_contexts:\n\
             \x20       extra: ../shared\n\
             \x20   develop:\n\
             \x20     watch:\n\
             \x20       - path: ./hotreload\n\
             \x20         action: sync\n\
             \x20         target: /srv/hotreload\n"
        ),
    );
    ws.write(
        "app/Dockerfile",
        &format!("FROM {IMAGE}\nCOPY --from=extra marker.txt /marker.txt\nCMD [\"cat\", \"/marker.txt\"]\n"),
    );
    ws.write("hotreload/page.txt", "first-save\n");
    // Unreferenced control: without it, a sync sending the whole tree would pass.
    ws.write("local-only.txt", "nothing references me\n");

    let built = ws
        .ulak(&server)
        .args(["docker", "compose", "build"])
        .output()
        .unwrap();
    must(&built, "ulak docker compose build");
    let ran = server.ssh(&format!("docker run --rm --pull=never {image}"));
    assert_eq!(
        must(&ran, "running the built image"),
        format!("from-the-sibling-{project}\n"),
        "the build copied the sibling context's file"
    );

    let synced = ws.ulak(&server).arg("sync").output().unwrap();
    must(&synced, "ulak sync after the build");
    let root = extract_remote_dir(&String::from_utf8_lossy(&synced.stderr))
        .expect("sync names the synchronized root");
    let listing = String::from_utf8_lossy(
        &server
            .ssh(&format!("cd {root} && find . -not -path './.*' | sort"))
            .stdout,
    )
    .into_owned();
    assert_eq!(
        remote(&server, &format!("{root}/shared/marker.txt")),
        Some(format!("from-the-sibling-{project}\n")),
        "the additional context travelled as a sibling of the project; the workspace holds:\n{listing}"
    );
    assert_eq!(
        remote(&server, &format!("{root}/proj/hotreload/page.txt")),
        Some("first-save\n".to_string()),
        "the watch path travelled; the workspace holds:\n{listing}"
    );
    assert_eq!(
        remote(&server, &format!("{root}/proj/local-only.txt")),
        None,
        "a file outside the footprint must stay on this machine; the workspace holds:\n{listing}"
    );

    ws.write("hotreload/page.txt", "second-save\n");
    let synced = ws.ulak(&server).arg("sync").output().unwrap();
    must(&synced, "ulak sync");
    assert_eq!(
        remote(&server, &format!("{root}/proj/hotreload/page.txt")),
        Some("second-save\n".to_string()),
        "a save under the watch path travels"
    );

    let doctor = ws.ulak(&server).arg("doctor").output().unwrap();
    let report = String::from_utf8_lossy(&doctor.stdout);
    let row = report
        .lines()
        .find(|l| l.contains("hotreload"))
        .unwrap_or_else(|| panic!("doctor does not list the watch path:\n{report}"));
    assert!(
        row.split_whitespace().any(|w| w == "watch"),
        "doctor lists hotreload as a watch path: {row:?}\n{report}"
    );
}

fn remote(server: &TestServer, path: &str) -> Option<String> {
    let out = server.ssh(&format!("cat {path}"));
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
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
