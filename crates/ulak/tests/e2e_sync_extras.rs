//! Two sync claims from the v0.4 work, checked against a real server.
//!
//! Conflicts: `ulak sync --keep-local` / `--keep-remote`. A file both
//! machines changed is held — both copies kept, on both ends — until the
//! user names which copy wins; then exactly that copy is on both ends and
//! the next sync has nothing left to say about it.
//!
//! Footprint: the two Compose references read beyond build contexts and
//! bind mounts. A `build.additional_contexts` directory OUTSIDE the
//! project must reach the build on the server, and a `develop.watch` path
//! must travel so `docker compose watch` there sees the edits. A control
//! file nothing references must stay here — without it, a sync that sends
//! the whole tree would pass both claims.
//!
//! One target rather than two so CI boots one fixture for both. The
//! scenarios share it (`TestServer::shared`) and run in parallel, each
//! with its own workspace, project name and image, removed on the way
//! out by `Remote`.

mod common;

use std::process::Output;

use common::{TestServer, Workspace, extract_remote_dir};

/// The Dockerfile's base; seeded in CI. No `# syntax=` line: that would
/// pull a frontend image from a registry.
const IMAGE: &str = "busybox";

/// What a scenario left on the server: its workspace, and the image it
/// built, if any.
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

// ─── conflicts ──────────────────────────────────────────────────────

/// Two files changed on both ends are both held by a plain sync; one
/// `sync` naming each with a different flag settles both, each in the
/// direction it was told, and leaves nothing held.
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

    // Both machines change both files, differently.
    ws.write("a.txt", "local-a\n");
    ws.write("b.txt", "local-b\n");
    must_say(
        &server.ssh(&format!(
            "printf 'remote-a\\n' > {remote_dir}/a.txt && printf 'remote-b\\n' > {remote_dir}/b.txt"
        )),
        "editing both files on the server",
    );

    // A plain sync holds both, names both, and overwrites neither end.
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

    // Refused as a whole: c.txt is on both ends and agreed, so it is in
    // no conflict and nothing moves.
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

    // Settled: a.txt keeps this machine's copy, b.txt the server's.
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

    // Nothing is held any more, and the files sync like any other again.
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

/// Succeeded; returns stderr, where sync reports.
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

// ─── the Compose footprint ──────────────────────────────────────────

/// A sibling directory named only in `build.additional_contexts` reaches
/// the build on the server, and a path named only in `develop.watch`
/// travels on every sync — while a file nothing references stays here.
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

    // `../shared` is a sibling of the project, referenced ONLY as a named
    // build context; `./hotreload` ONLY as a watch path.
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
    ws.write("local-only.txt", "nothing references me\n");

    let built = ws
        .ulak(&server)
        .args(["docker", "compose", "build"])
        .output()
        .unwrap();
    must(&built, "ulak docker compose build");
    // The image's bytes, not the build's exit status: the file came from
    // the sibling context on the server.
    let ran = server.ssh(&format!("docker run --rm --pull=never {image}"));
    assert_eq!(
        must(&ran, "running the built image"),
        format!("from-the-sibling-{project}\n"),
        "the build copied the sibling context's file"
    );

    // The synchronized root on the server, as a sync names it. The sibling
    // widens it to the project's parent, so the project is `proj` under
    // it and the sibling context `shared`, side by side.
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

    // A later save under the watch path reaches the server with a sync.
    ws.write("hotreload/page.txt", "second-save\n");
    let synced = ws.ulak(&server).arg("sync").output().unwrap();
    must(&synced, "ulak sync");
    assert_eq!(
        remote(&server, &format!("{root}/proj/hotreload/page.txt")),
        Some("second-save\n".to_string()),
        "a save under the watch path travels"
    );

    // And doctor's footprint names the path for the reason it travels.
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

/// The file's bytes on the server, or `None` when it is not there.
fn remote(server: &TestServer, path: &str) -> Option<String> {
    let out = server.ssh(&format!("cat {path}"));
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Succeeded; returns stdout.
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
