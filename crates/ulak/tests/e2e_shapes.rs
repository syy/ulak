mod common;

use std::path::Path;

use common::{TestServer, Workspace};

const NOISE_MB: usize = 40;

fn monorepo(server: &TestServer) -> Workspace {
    server.needs_image("nginx:alpine");
    let ws = Workspace::new();
    std::fs::remove_file(ws.project.join("compose.yaml")).unwrap();
    ws.set_host(&server.alias);
    build_monorepo(&ws);
    ws
}

#[test]
fn a_stack_in_a_subdirectory_mounts_its_siblings_and_writes_back_into_the_repo() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = monorepo(&server);
    // Armed before the first container, not after the last assertion.
    let _teardown = Teardown {
        server: &server,
        ws: &ws,
        stack: true,
    };

    shape_subdir_with_sibling_mount(&server, &ws);
    the_workspace_runs_both_ways(&server, &ws);
}

#[test]
fn a_reference_two_levels_up_keeps_its_layout_on_the_server() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = monorepo(&server);
    let _teardown = Teardown {
        server: &server,
        ws: &ws,
        stack: false,
    };
    shape_deep_reference(&server, &ws);
}

#[test]
fn absolute_tilde_and_relative_paths_are_told_apart() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = monorepo(&server);
    let _teardown = Teardown {
        server: &server,
        ws: &ws,
        stack: false,
    };
    shape_escaping_paths(&server, &ws);
}

#[test]
fn a_profile_that_stays_inside_keeps_the_layout_and_rules_of_one_that_did_not() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    let _forget = Forget {
        server: &server,
        ws: &ws,
    };
    ws.write(
        "compose.yaml",
        "services:\n  app:\n    image: alpine:3.20\n    profiles: [app]\n    volumes:\n      \
         - ./src:/src:ro\n      - ./data:/data\n  web:\n    image: alpine:3.20\n    \
         profiles: [web]\n    volumes:\n      - ./src:/src:ro\n      - ../web:/web:ro\n",
    );
    ws.write("ulak.toml", "[sync]\nprotect = [\"data/\"]\n");
    ws.write("src/main.txt", "SRC-OK\n");
    ws.write("data/db.txt", "LOCAL-COPY\n");
    let web = ws.project.parent().expect("a parent").join("web");
    std::fs::create_dir_all(&web).unwrap();
    std::fs::write(web.join("index.html"), "WEB-OK\n").unwrap();
    let sync = |profile: &str| {
        ws.ulak(&server)
            .args(["--profile", profile, "sync"])
            .output()
            .unwrap()
    };

    let wide = sync("web");
    assert!(
        wide.status.success(),
        "the profile that reaches ../web did not sync:\n{}",
        String::from_utf8_lossy(&wide.stderr)
    );
    assert_eq!(remote_bytes(&server, &ws, "index.html"), "WEB-OK\n");
    let laid_out = remote_find(&server, &ws, "main.txt", "-print");

    let narrow = sync("app");
    assert!(
        narrow.status.success(),
        "the profile that stays inside the project was refused:\n{}",
        String::from_utf8_lossy(&narrow.stderr)
    );
    assert_eq!(remote_bytes(&server, &ws, "main.txt"), "SRC-OK\n");
    assert_eq!(
        remote_find(&server, &ws, "main.txt", "-print"),
        laid_out,
        "the narrower profile moved the layout the server holds"
    );
    assert_eq!(
        remote_bytes(&server, &ws, "db.txt"),
        "",
        "protect = [\"data/\"] let this project's data/ travel under the wider layout"
    );
}

fn remote_bytes(server: &TestServer, ws: &Workspace, name: &str) -> String {
    remote_find(server, ws, name, "-exec cat {} +")
}

// An empty answer must mean the file is absent, not that nothing was searched.
fn remote_find(server: &TestServer, ws: &Workspace, name: &str, action: &str) -> String {
    let ids = ws.workspace_ids();
    assert!(
        !ids.is_empty(),
        "no workspace recorded, so a missing {name} would prove nothing"
    );
    let mut out = String::new();
    for id in ids {
        let root = ws.remote_workspace_root(&id);
        let found = server.ssh(&format!("find {root} -type f -name {name} {action}"));
        assert!(
            found.status.success(),
            "find under {root} failed:\n{}",
            String::from_utf8_lossy(&found.stderr)
        );
        out.push_str(&String::from_utf8_lossy(&found.stdout));
    }
    out
}

struct Forget<'a> {
    server: &'a TestServer,
    ws: &'a Workspace,
}

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.ws.forget_on_server(self.server);
    }
}

fn build_monorepo(ws: &Workspace) {
    ws.write(
        "stack/compose.dev.yaml",
        "services:\n  web:\n    image: nginx:alpine\n    \
         command: [\"sh\", \"-c\", \"sleep 600\"]\n    volumes:\n      \
         - ./site:/site:ro\n      - ../shared/certs:/certs:ro\n      \
         - ./work:/work\n",
    );
    ws.write(
        "stack/compose.extra.yaml",
        "services:\n  web:\n    environment:\n      LAYER: second-file\n",
    );
    ws.write("stack/site/index.html", "SITE-OK");
    ws.write("stack/work/.keep", "");
    ws.write("shared/certs/dev.pem", "CERT-OK");

    ws.write(
        "deep/a/b/compose.yaml",
        "services:\n  reader:\n    image: nginx:alpine\n    \
         command: [\"sh\", \"-c\", \"sleep 600\"]\n    volumes:\n      \
         - ../../assets:/assets:ro\n",
    );
    ws.write("deep/assets/logo.txt", "ASSET-OK");

    let noise = ws.project.join("noise/vendor");
    std::fs::create_dir_all(&noise).unwrap();
    std::fs::write(noise.join("blob.bin"), vec![0u8; NOISE_MB * 1024 * 1024]).unwrap();
}

fn shape_subdir_with_sibling_mount(server: &TestServer, ws: &Workspace) {
    // No `-p`: Docker resolves the project per command, so later commands would miss it.
    let out = ws
        .ulak(server)
        .current_dir(ws.project.join("stack"))
        .args([
            "docker",
            "compose",
            "-f",
            "compose.dev.yaml",
            "-f",
            "compose.extra.yaml",
            "up",
            "-d",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "up from a subdirectory failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let seen = exec(
        server,
        ws,
        "cat /site/index.html /certs/dev.pem; echo \"$LAYER\"",
    );
    for expected in ["SITE-OK", "CERT-OK", "second-file"] {
        assert!(
            seen.contains(expected),
            "{expected:?} never reached the container:\n{seen}"
        );
    }

    let workspace = sync_and_locate(server, ws);
    let listing = server.ssh(&format!("ls -A {workspace}"));
    let listing = String::from_utf8_lossy(&listing.stdout).to_string();
    assert!(
        listing.contains("stack") && listing.contains("shared"),
        "the workspace must hold exactly the footprint's anchor layout:\n{listing}"
    );
    assert!(
        !listing.contains("noise"),
        "a directory nothing references must not be synced:\n{listing}"
    );
    let du = server.ssh(&format!("du -sm {workspace} | cut -f1"));
    let mb: usize = String::from_utf8_lossy(&du.stdout)
        .trim()
        .parse()
        .unwrap_or(9999);
    assert!(
        mb < NOISE_MB / 2,
        "the workspace is {mb} MB — the {NOISE_MB} MB sibling must not have travelled"
    );

    let out = ws
        .ulak(server)
        .current_dir(ws.project.join("stack/site"))
        .args(["-f", "../compose.dev.yaml", "-f", "../compose.extra.yaml"])
        .arg("status")
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "status from a subdirectory failed:\n{shown}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        shown.contains("compose.dev.yaml") && shown.contains("compose.extra.yaml"),
        "the explicit invocation did not reach a subdirectory:\n{shown}"
    );
}

fn the_workspace_runs_both_ways(server: &TestServer, ws: &Workspace) {
    let dir = ws.project.join("stack");

    let out = ws
        .ulak(server)
        .current_dir(&dir)
        .args([
            "docker",
            "compose",
            "-f",
            "compose.dev.yaml",
            "-f",
            "compose.extra.yaml",
            "exec",
            "-T",
            "web",
            "sh",
            "-c",
            "mkdir -p /work/migrations && echo CREATE-TABLE > /work/migrations/001_init.sql",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "the generator command failed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let landed = dir.join("work/migrations/001_init.sql");
    assert!(
        landed.is_file(),
        "what the container produced must land in the repo, like a local bind mount"
    );
    assert!(
        std::fs::read_to_string(&landed)
            .unwrap()
            .contains("CREATE-TABLE")
    );

    ws.write("stack/site/index.html", "SITE-OK-EDITED");
    ws.ulak(server)
        .current_dir(&dir)
        .args(["-f", "compose.dev.yaml", "-f", "compose.extra.yaml"])
        .arg("sync")
        .assert()
        .success();
    assert!(
        landed.is_file(),
        "a generated file must survive an ordinary edit"
    );

    std::fs::remove_file(dir.join("work/.keep")).unwrap();
    ws.ulak(server)
        .current_dir(&dir)
        .args(["-f", "compose.dev.yaml", "-f", "compose.extra.yaml"])
        .arg("sync")
        .assert()
        .success();
    let workspace = sync_and_locate(server, ws);
    assert!(
        server
            .ssh(&format!("test ! -e {workspace}/stack/work/.keep"))
            .status
            .success(),
        "a file the user deleted must be removed on the server too"
    );
    assert!(
        server
            .ssh(&format!(
                "test -e {workspace}/stack/work/migrations/001_init.sql"
            ))
            .status
            .success(),
        "…while the container's own file stays put"
    );
}

fn shape_deep_reference(server: &TestServer, ws: &Workspace) {
    let out = ws
        .ulak(server)
        .current_dir(ws.project.join("deep/a/b"))
        .arg("sync")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        out.status.success(),
        "deep-reference sync failed:\n{stderr}"
    );
    let workspace = common::extract_remote_dir(&stderr).expect("remote dir");

    for (rel, needle) in [
        ("a/b/compose.yaml", "reader"),
        ("assets/logo.txt", "ASSET-OK"),
    ] {
        let cat = server.ssh(&format!("cat {workspace}/{rel} 2>&1"));
        assert!(
            String::from_utf8_lossy(&cat.stdout).contains(needle),
            "{rel} did not arrive with its layout intact"
        );
    }
    server.ssh(&format!("rm -rf {}", parent_of(&workspace)));
}

fn shape_escaping_paths(server: &TestServer, ws: &Workspace) {
    ws.write(
        "escaping/compose.yaml",
        "services:\n  mix:\n    image: nginx:alpine\n    volumes:\n      \
         - ./local:/a:ro\n      - /etc/hostname:/b:ro\n      \
         - ~/ulak-e2e-nowhere:/c:ro\n",
    );
    ws.write("escaping/local/here.txt", "LOCAL-OK");

    let out = ws
        .ulak(server)
        .current_dir(ws.project.join("escaping"))
        .arg("doctor")
        .output()
        .unwrap();
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("SYNC") && text.contains("local"),
        "the relative mount must be synced:\n{text}"
    );
    assert!(
        text.contains("SERVER") && text.contains("/etc/hostname"),
        "an absolute path must classify as the server's own:\n{text}"
    );
    assert!(
        text.contains("MISSING") && text.contains("ulak-e2e-nowhere"),
        "a tilde path must classify server-side, not as a local one:\n{text}"
    );
    assert!(
        !out.status.success(),
        "a missing server path must fail doctor"
    );

    let out = ws
        .ulak(server)
        .current_dir(ws.project.join("escaping"))
        .arg("sync")
        .output()
        .unwrap();
    if let Some(workspace) = common::extract_remote_dir(&String::from_utf8_lossy(&out.stderr)) {
        server.ssh(&format!("rm -rf {}", parent_of(&workspace)));
    }
}

fn exec(server: &TestServer, ws: &Workspace, script: &str) -> String {
    let out = ws
        .ulak(server)
        .current_dir(ws.project.join("stack"))
        .args([
            "docker",
            "compose",
            "-f",
            "compose.dev.yaml",
            "-f",
            "compose.extra.yaml",
            "exec",
            "-T",
            "web",
            "sh",
            "-c",
            script,
        ])
        .output()
        .unwrap();
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn sync_and_locate(server: &TestServer, ws: &Workspace) -> String {
    let out = ws
        .ulak(server)
        .current_dir(ws.project.join("stack"))
        .args(["-f", "compose.dev.yaml", "-f", "compose.extra.yaml"])
        .arg("sync")
        .output()
        .unwrap();
    common::extract_remote_dir(&String::from_utf8_lossy(&out.stderr)).expect("remote dir")
}

fn parent_of(remote_dir: &str) -> String {
    Path::new(remote_dir)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| remote_dir.to_string())
}

// Declare after the `Workspace`: it drops first, while the ids in the workspace's
// TempDir HOME are still readable.
struct Teardown<'a> {
    server: &'a TestServer,
    ws: &'a Workspace,
    stack: bool,
}

impl Drop for Teardown<'_> {
    fn drop(&mut self) {
        if self.stack {
            self.ws
                .ulak(self.server)
                .current_dir(self.ws.project.join("stack"))
                .args([
                    "docker",
                    "compose",
                    "-f",
                    "compose.dev.yaml",
                    "-f",
                    "compose.extra.yaml",
                    "down",
                    "--remove-orphans",
                ])
                .output()
                .ok();
        }
        // Removes by recorded id: syncing while a test unwinds is what must not happen.
        self.ws.forget_on_server(self.server);
    }
}
