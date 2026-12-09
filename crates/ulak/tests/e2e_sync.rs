//! The sync scenarios form one `Chain`: each step is the state the next one needs.

mod common;

use std::time::Duration;

use common::{Chain, TestServer, Workspace, extract_remote_dir};

struct RemotePathCleanup<'a> {
    server: &'a TestServer,
    paths: Vec<String>,
}

impl<'a> RemotePathCleanup<'a> {
    fn new(server: &'a TestServer) -> RemotePathCleanup<'a> {
        RemotePathCleanup {
            server,
            paths: Vec::new(),
        }
    }

    fn remember(&mut self, path: String) -> String {
        self.paths.push(path.clone());
        path
    }
}

impl Drop for RemotePathCleanup<'_> {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = self.server.ssh_quiet(&format!("rm -rf {path}"));
        }
        if let Some(parent) = self.paths.first().and_then(|p| p.rsplit_once('/')) {
            let _ = self.server.ssh_quiet(&format!("rmdir {}", parent.0));
        }
    }
}

const CHAIN: &[&str] = &[
    "init writes only the project config and leaves Git alone",
    "the first sync puts the tree on the server, privately",
    "an edit travels and a deleted file disappears",
    "a directory the user removed leaves the server",
    "protect keeps the container's own data",
    "the deletion budget refuses, states the drift, then applies it",
    "a dry run touches nothing",
    "a file born mid-sync is still deletable",
    "a deletion that lands mid-pull stays deleted",
];

#[test]
fn phase1_init_and_sync() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    // The stall shim is the server's; see `TestServer::exclusive_sync`.
    let _solo = TestServer::exclusive_sync();
    let ws = Workspace::new();
    let mut chain = Chain::new(CHAIN);

    chain.link(|| scenario_init(&server, &ws));
    let remote_dir = chain.link(|| scenario_first_sync(&server, &ws));
    chain.link(|| scenario_edit_and_delete(&server, &ws, &remote_dir));
    chain.link(|| scenario_an_empty_directory_leaves_when_you_remove_it(&server, &ws, &remote_dir));
    chain.link(|| scenario_protect_survives(&server, &ws, &remote_dir));
    chain.link(|| scenario_deletion_budget(&server, &ws, &remote_dir));
    chain.link(|| scenario_dry_run_touches_nothing(&server, &ws, &remote_dir));
    chain.link(|| scenario_a_file_born_mid_sync_is_still_deletable(&server, &ws, &remote_dir));
    chain.link(|| scenario_a_deletion_that_lands_mid_pull_stays_deleted(&server, &ws, &remote_dir));
    chain.finish();

    // Harness boundary: remove only our own ~/.ulak/workspaces subtree.
    if let Some((hash_dir, _)) = remote_dir.rsplit_once('/') {
        server.ssh(&format!("rm -rf {hash_dir}"));
    }
}

#[test]
fn sync_with_no_host_configured_points_at_init() {
    let ws = Workspace::new();
    let out = ws.ulak_alone().arg("sync").assert().failure();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).to_string();
    assert!(
        stderr.contains("ulak init"),
        "error must suggest init, got:\n{stderr}"
    );
}

#[test]
fn init_without_a_host_scaffolds_only_the_project_file() {
    let ws = Workspace::new();
    std::fs::remove_file(ws.project.join("compose.yaml")).unwrap();
    std::fs::write(ws.project.join(".gitignore"), "keep-this/\n").unwrap();

    let out = ws.ulak_alone().arg("init").assert().success();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr);
    assert!(stderr.contains("no Compose file found"));

    let path = ws.project.join("ulak.toml");
    let first = std::fs::read_to_string(&path).unwrap();
    assert!(toml::from_str::<toml::Value>(&first).is_ok());
    assert!(first.contains("# host = \"my-server\""));
    assert!(!ws.project.join("ulak.local.toml").exists());
    assert!(!ws.home.join(".config/ulak/config.toml").exists());
    assert_eq!(
        std::fs::read_to_string(ws.project.join(".gitignore")).unwrap(),
        "keep-this/\n"
    );

    ws.ulak_alone().arg("init").assert().success();
    assert_eq!(std::fs::read_to_string(path).unwrap(), first);
}

#[test]
fn init_with_a_host_refuses_to_overwrite_an_existing_project_file() {
    let ws = Workspace::new();
    let path = ws.project.join("ulak.toml");
    std::fs::write(&path, "host = \"keep-me\"\n").unwrap();

    let out = ws
        .ulak_alone()
        .args(["init", "replace-me"])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr);
    assert!(stderr.contains("already exists"));
    assert!(stderr.contains("was not applied"));
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "host = \"keep-me\"\n"
    );
}

#[test]
fn option_shaped_hosts_are_rejected_by_the_real_cli() {
    let ws = Workspace::new();
    let path = ws.project.join("ulak.toml");
    std::fs::write(&path, "host = \"user@-oProxyCommand=anything\"\n").unwrap();

    let out = ws.ulak_alone().args(["docker", "info"]).assert().failure();
    assert!(String::from_utf8_lossy(&out.get_output().stderr).contains("not a valid destination"));

    std::fs::remove_file(&path).unwrap();
    let out = ws
        .ulak_alone()
        .args(["init", "--", "-oProxyCommand=anything"])
        .assert()
        .failure();
    assert!(String::from_utf8_lossy(&out.get_output().stderr).contains("not a valid destination"));
    assert!(!path.exists(), "init must not persist an unusable host");
}

#[test]
fn global_project_and_local_hosts_drive_real_ssh_in_cascade_order() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = Workspace::new();
    let xdg = ws.home.join("xdg-config");
    let global = xdg.join("ulak/config.toml");
    std::fs::create_dir_all(global.parent().unwrap()).unwrap();
    std::fs::write(&global, format!("host = {:?}\n", server.alias)).unwrap();

    ws.ulak(&server)
        .env("XDG_CONFIG_HOME", &xdg)
        .arg("init")
        .assert()
        .success();

    ws.ulak(&server)
        .env("XDG_CONFIG_HOME", &xdg)
        .args(["docker", "info", "--format", "{{.Name}}"])
        .assert()
        .success();

    std::fs::write(&global, "host = \"-global-must-not-win\"\n").unwrap();
    std::fs::write(
        ws.project.join("ulak.toml"),
        format!("host = {:?}\n", server.alias),
    )
    .unwrap();
    ws.ulak(&server)
        .env("XDG_CONFIG_HOME", &xdg)
        .args(["docker", "info", "--format", "{{.Name}}"])
        .assert()
        .success();

    std::fs::write(
        ws.project.join("ulak.toml"),
        "host = \"-project-must-not-win\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.project.join("ulak.local.toml"),
        format!("host = {:?}\n", server.alias),
    )
    .unwrap();
    ws.ulak(&server)
        .env("XDG_CONFIG_HOME", &xdg)
        .args(["docker", "info", "--format", "{{.Name}}"])
        .assert()
        .success();
}

fn scenario_init(server: &TestServer, ws: &Workspace) {
    std::fs::create_dir_all(ws.project.join(".git")).unwrap();
    std::fs::write(ws.project.join(".gitignore"), "existing-rule/\n").unwrap();

    let out = ws
        .ulak(server)
        .args(["init", &server.alias])
        .assert()
        .success();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).to_string();
    assert!(
        stderr.contains("next: ulak ") && stderr.contains(" doctor"),
        "init must point at doctor:\n{stderr}"
    );
    assert!(!stderr.contains("probing"), "init must not contact SSH");

    let project = std::fs::read_to_string(ws.project.join("ulak.toml")).unwrap();
    assert!(project.contains(&format!("host = \"{}\"", server.alias)));
    assert!(!ws.home.join(".config/ulak/config.toml").exists());
    assert!(!ws.project.join("ulak.local.toml").exists());
    let gitignore = std::fs::read_to_string(ws.project.join(".gitignore")).unwrap();
    assert_eq!(gitignore, "existing-rule/\n");
}

#[test]
fn init_is_offline_even_for_an_unreachable_host() {
    let ws = Workspace::new();
    ws.ulak_alone()
        .args(["init", "192.0.2.1"])
        .assert()
        .success();

    let project = std::fs::read_to_string(ws.project.join("ulak.toml")).unwrap();
    assert!(project.contains("host = \"192.0.2.1\""));
}

fn scenario_first_sync(server: &TestServer, ws: &Workspace) -> String {
    // .gitignore has no say in what travels. `[sync] exclude`/`include` sit in the checkout
    // layer, which a later scenario's rewrite of ulak.toml leaves in place.
    let gi = ws.project.join(".gitignore");
    let mut text = std::fs::read_to_string(&gi).unwrap();
    text.push_str("node_modules/\n.env\ndist/\n");
    std::fs::write(&gi, text).unwrap();
    std::fs::write(
        ws.project.join("ulak.local.toml"),
        "[sync]\nexclude = [\"node_modules/\"]\ninclude = [\"node_modules/patched/\"]\n",
    )
    .unwrap();

    ws.write("site/index.html", "hello-v1");
    ws.write(".env", "GREETING=from-dotenv");
    ws.write("dist/bundle.js", "built-locally");
    ws.write("node_modules/pkg/big.js", "never-synced");
    ws.write("node_modules/patched/fix.js", "patched-locally");
    ws.write("app/main.py", "print(1)");

    let out = ws.ulak(server).arg("sync").assert().success();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).to_string();
    let remote_dir =
        extract_remote_dir(&stderr).unwrap_or_else(|| panic!("no remote dir in output:\n{stderr}"));

    let cat = server.ssh(&format!("cat {remote_dir}/site/index.html"));
    assert_eq!(String::from_utf8_lossy(&cat.stdout).trim(), "hello-v1");
    for (path, bytes) in [
        (".env", "GREETING=from-dotenv"),
        ("dist/bundle.js", "built-locally"),
    ] {
        let cat = server.ssh(&format!("cat {remote_dir}/{path}"));
        assert_eq!(
            String::from_utf8_lossy(&cat.stdout),
            bytes,
            "gitignored {path} must reach the server: a bind mount shows it to the container"
        );
    }
    assert!(
        server
            .ssh(&format!("test ! -e {remote_dir}/node_modules/pkg"))
            .status
            .success(),
        "[sync] exclude must keep node_modules off the server"
    );
    let cat = server.ssh(&format!("cat {remote_dir}/node_modules/patched/fix.js"));
    assert_eq!(
        String::from_utf8_lossy(&cat.stdout),
        "patched-locally",
        "[sync] include must take node_modules/patched back out of the exclude"
    );
    let workspace_root = remote_dir.rsplit_once('/').unwrap().0;
    let namespace_root = workspace_root.rsplit_once('/').unwrap().0;
    for dir in [".ulak/workspaces", namespace_root, workspace_root] {
        let mode = server.ssh(&format!(
            "stat -c %a {dir} 2>/dev/null || stat -f %Lp {dir}"
        ));
        assert_eq!(
            String::from_utf8_lossy(&mode.stdout).trim(),
            "700",
            "{dir} must be private"
        );
    }
    remote_dir
}

fn scenario_edit_and_delete(server: &TestServer, ws: &Workspace, remote_dir: &str) {
    ws.write("site/index.html", "hello-v2");
    ws.ulak(server).arg("sync").assert().success();
    let cat = server.ssh(&format!("cat {remote_dir}/site/index.html"));
    assert_eq!(String::from_utf8_lossy(&cat.stdout).trim(), "hello-v2");

    std::fs::remove_file(ws.project.join("app/main.py")).unwrap();
    ws.ulak(server).arg("sync").assert().success();
    assert!(
        server
            .ssh(&format!("test ! -e {remote_dir}/app/main.py"))
            .status
            .success(),
        "deleted local file must disappear from the workspace"
    );
}

fn scenario_an_empty_directory_leaves_when_you_remove_it(
    server: &TestServer,
    ws: &Workspace,
    remote_dir: &str,
) {
    for (name, file) in [("moved", Some("inner.txt")), ("hollow", None)] {
        match file {
            Some(f) => ws.write(&format!("site/{name}/deeper/{f}"), "dir-content"),
            None => {
                std::fs::create_dir_all(ws.project.join(format!("site/{name}/deeper"))).unwrap()
            }
        }
        ws.ulak(server).arg("sync").assert().success();
        assert!(
            server
                .ssh(&format!("test -d {remote_dir}/site/{name}/deeper"))
                .status
                .success(),
            "site/{name}/deeper must reach the workspace before the test can remove it"
        );

        std::fs::remove_dir_all(ws.project.join(format!("site/{name}"))).unwrap();
        ws.ulak(server).arg("sync").assert().success();
        assert!(
            server
                .ssh(&format!("test ! -e {remote_dir}/site/{name}"))
                .status
                .success(),
            "the directory the user removed is still on the server, and nothing \
             in the pipeline can ever remove it:\n{}",
            String::from_utf8_lossy(
                &server
                    .ssh(&format!("ls -laR {remote_dir}/site/{name} 2>&1"))
                    .stdout
            )
        );
        assert!(
            !ws.project.join(format!("site/{name}")).exists(),
            "site/{name} came back into the repo from the server — it is now on \
             both sides, and neither side can remove it"
        );
    }
}

fn scenario_protect_survives(server: &TestServer, ws: &Workspace, remote_dir: &str) {
    // `cache[old]` has rsync glob metacharacters; unescaped filter rules silently drop it.
    ws.write(
        "ulak.toml",
        &format!(
            "host = {:?}\n[sync]\nprotect = [\"data/\", \"cache[old]/\", \"/logs\"]\n[forward]\nauto = true\n",
            server.alias
        ),
    );
    // A stale local copy is what makes an overwritten protected file visible.
    ws.write("logs/app.log", "LOCAL-STALE\n");
    assert!(
        server
            .ssh(&format!(
                "mkdir -p {remote_dir}/data '{remote_dir}/cache[old]' {remote_dir}/logs \
                 && echo server-owned > {remote_dir}/data/db.bin \
                 && echo bracket-owned > '{remote_dir}/cache[old]/state.bin' \
                 && echo live-log > {remote_dir}/logs/app.log"
            ))
            .status
            .success()
    );

    ws.ulak(server).arg("sync").assert().success();
    let cat = server.ssh(&format!("cat {remote_dir}/data/db.bin"));
    assert_eq!(
        String::from_utf8_lossy(&cat.stdout).trim(),
        "server-owned",
        "protect path must survive a sync that would otherwise delete it"
    );
    let cat = server.ssh(&format!("cat '{remote_dir}/cache[old]/state.bin'"));
    assert_eq!(
        String::from_utf8_lossy(&cat.stdout).trim(),
        "bracket-owned",
        "protect must hold even when the path contains rsync glob chars"
    );
    let cat = server.ssh(&format!("cat {remote_dir}/logs/app.log"));
    assert_eq!(
        String::from_utf8_lossy(&cat.stdout).trim(),
        "live-log",
        "a leading slash must protect, not void: the stale local copy \
         overwrote the server's live one"
    );
    assert_eq!(
        std::fs::read_to_string(ws.project.join("logs/app.log")).unwrap(),
        "LOCAL-STALE\n",
        "and protect holds in the other direction too: the server's copy \
         must not come home"
    );

    // One file is under the default deletion budget of 25, so nothing asks first.
    std::fs::remove_dir_all(ws.project.join("logs")).unwrap();
    ws.ulak(server).arg("sync").assert().success();
    let cat = server.ssh(&format!("cat {remote_dir}/logs/app.log"));
    assert_eq!(
        String::from_utf8_lossy(&cat.stdout).trim(),
        "live-log",
        "deleting the local copy must not take `rm -f` to the server's only one"
    );
}

fn scenario_deletion_budget(server: &TestServer, ws: &Workspace, remote_dir: &str) {
    // ulak deletes only what it put there, so sync these before deleting them locally.
    for i in 1..=30 {
        ws.write(&format!("junk/f{i}.txt"), "x");
    }
    ws.ulak(server).arg("sync").assert().success();
    assert!(
        server
            .ssh(&format!("test -e {remote_dir}/junk/f30.txt"))
            .status
            .success(),
        "the files must reach the server before they can be deleted"
    );
    std::fs::remove_dir_all(ws.project.join("junk")).unwrap();

    // 30 pending deletions > default budget 25; no tty → refuse, delete nothing.
    let out = ws.ulak(server).arg("sync").assert().failure();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).to_string();
    assert!(
        stderr.contains("--max-delete"),
        "budget error must show the escape hatch:\n{stderr}"
    );
    assert!(
        server
            .ssh(&format!("test -e {remote_dir}/junk/f30.txt"))
            .status
            .success(),
        "over-budget sync must not delete anything"
    );

    let out = ws.ulak(server).arg("status").output().unwrap();
    let shown =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    assert!(
        shown.contains("no longer has are still on the server") && shown.contains("--max-delete"),
        "status must state the drift and how to end it:\n{shown}"
    );

    ws.ulak(server)
        .args(["sync", "--max-delete", "40"])
        .assert()
        .success();
    assert!(
        server
            .ssh(&format!("test ! -e {remote_dir}/junk"))
            .status
            .success(),
        "raised budget must allow the deletions"
    );

    let out = ws.ulak(server).arg("status").output().unwrap();
    let shown =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    assert!(
        !shown.contains("no longer has are still on the server"),
        "the drift notice must clear once the deletions are applied:\n{shown}"
    );
}

fn scenario_a_file_born_mid_sync_is_still_deletable(
    server: &TestServer,
    ws: &Workspace,
    remote_dir: &str,
) {
    let _ = std::fs::remove_file(ws.project.join("site/racy.txt"));

    // A channel push sends only the walk's answer, so a file born after it waits for the next
    // sync; an rsync push picks it up at once. Either way the sending sync must claim it.
    server.stall_the_push(5);
    let sync = ws
        .ulak_raw(server)
        .arg("sync")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn ulak sync");
    let _ = server.wait_until_the_push_starts(Duration::from_secs(2));
    ws.write("site/racy.txt", "born-mid-sync");
    let out = sync.wait_with_output().expect("sync");
    server.stop_stalling_the_push();
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "mid-sync push failed:\n{said}");
    if !server
        .ssh(&format!("test -e {remote_dir}/site/racy.txt"))
        .status
        .success()
    {
        ws.ulak(server).arg("sync").assert().success();
    }
    assert!(
        server
            .ssh(&format!("test -e {remote_dir}/site/racy.txt"))
            .status
            .success(),
        "a file born mid-sync never travelled:\n{said}"
    );

    std::fs::remove_file(ws.project.join("site/racy.txt")).unwrap();
    ws.ulak(server).arg("sync").assert().success();
    assert!(
        server
            .ssh(&format!("test ! -e {remote_dir}/site/racy.txt"))
            .status
            .success(),
        "a file that arrived mid-sync is stuck on the server forever"
    );
}

// The stack's rewrite must happen inside the held window: the push runs first and would
// overwrite an earlier one.
fn scenario_a_deletion_that_lands_mid_pull_stays_deleted(
    server: &TestServer,
    ws: &Workspace,
    remote_dir: &str,
) {
    ws.write("site/deleted-mid-pull.txt", "the user's file");
    ws.write("site/rewritten-by-the-stack.txt", "before");
    ws.write("site/dir-removed-mid-pull/deeper/inner.txt", "dir-content");
    ws.write(
        "site/big-rewritten-by-the-stack.bin",
        &"x".repeat(1_500_000),
    );
    ws.ulak(server).arg("sync").assert().success();
    for f in [
        "deleted-mid-pull.txt",
        "rewritten-by-the-stack.txt",
        "dir-removed-mid-pull/deeper/inner.txt",
        "big-rewritten-by-the-stack.bin",
    ] {
        assert!(
            server
                .ssh(&format!("test -e {remote_dir}/site/{f}"))
                .status
                .success(),
            "site/{f} must be in the workspace, and claimed by the ledger, \
             before the race means anything"
        );
    }

    // `touched_since` protects files stamped within a second of the reconcile's start, so the
    // file the stack rewrites must be older than that.
    std::thread::sleep(std::time::Duration::from_secs(2));
    // Sends the down leg through rsync: a rewrite the channel refuses by size.
    let rewrite = server.ssh(&format!(
        "head -c 1500000 /dev/urandom > {remote_dir}/site/big-rewritten-by-the-stack.bin"
    ));
    assert!(
        rewrite.status.success(),
        "the stack rewrites the large file"
    );

    server.stall_the_pull(20);
    let sync = ws
        .ulak_raw(server)
        .arg("sync")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn ulak sync");
    assert!(
        server.wait_until_the_pull_starts(std::time::Duration::from_secs(180)),
        "the pull never started, so nothing was proved either way"
    );
    std::fs::remove_file(ws.project.join("site/deleted-mid-pull.txt")).unwrap();
    std::fs::remove_dir_all(ws.project.join("site/dir-removed-mid-pull")).unwrap();
    server.ssh(&format!(
        "printf 'made-by-the-stack' > {remote_dir}/site/made-by-the-stack.txt && \
         printf 'after' > {remote_dir}/site/rewritten-by-the-stack.txt"
    ));
    let out = sync.wait_with_output().expect("sync");
    server.stop_stalling_the_pull();
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(out.status.success(), "sync failed:\n{said}");

    // Collect all three facts before asserting, so a fix that trades one half shows as a trade.
    let seen = |rel: &str| match std::fs::read_to_string(ws.project.join(rel)) {
        Ok(text) => format!("{text:?}"),
        Err(_) => "absent".to_string(),
    };
    // `--update` compares whole-second mtimes; print both clocks first.
    eprintln!(
        "held-pull window mtimes: local rewritten={:?} remote rewritten={} remote now={}",
        std::fs::metadata(ws.project.join("site/rewritten-by-the-stack.txt"))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs()),
        String::from_utf8_lossy(
            &server
                .ssh(&format!(
                    "stat -c %Y {remote_dir}/site/rewritten-by-the-stack.txt 2>/dev/null"
                ))
                .stdout
        )
        .trim(),
        String::from_utf8_lossy(&server.ssh("date +%s").stdout).trim(),
    );
    eprintln!(
        "held-pull window: deleted-mid-pull.txt {} · dir-removed-mid-pull {} · \
         made-by-the-stack.txt {} · rewritten-by-the-stack.txt {}",
        seen("site/deleted-mid-pull.txt"),
        if ws.project.join("site/dir-removed-mid-pull").exists() {
            "back"
        } else {
            "absent"
        },
        seen("site/made-by-the-stack.txt"),
        seen("site/rewritten-by-the-stack.txt"),
    );

    assert!(
        !ws.project.join("site/deleted-mid-pull.txt").exists(),
        "the file came back from the server. Nothing local may be deleted to \
         undo that, so the user's deletion is now unrecoverable:\n{said}"
    );
    assert!(
        !ws.project.join("site/dir-removed-mid-pull").exists(),
        "a directory the user removed came back — as a shell or with its \
         contents, both are junk nothing here may delete:\n{said}"
    );
    assert_ne!(
        std::fs::read(ws.project.join("site/big-rewritten-by-the-stack.bin")).unwrap(),
        "x".repeat(1_500_000).into_bytes(),
        "the rewrite the window was held open for never came home:\n{said}"
    );
    ws.ulak(server).arg("sync").assert().success();
    assert!(
        !ws.project.join("site/deleted-mid-pull.txt").exists()
            && !ws.project.join("site/dir-removed-mid-pull").exists(),
        "a deletion made mid-pull came back on the following reconcile"
    );
    assert_eq!(
        std::fs::read_to_string(ws.project.join("site/made-by-the-stack.txt")).ok(),
        Some("made-by-the-stack".to_string()),
        "a file the stack created never came home — the pull's whole \
         reason to exist:\n{said}"
    );
    assert_eq!(
        std::fs::read_to_string(ws.project.join("site/rewritten-by-the-stack.txt")).ok(),
        Some("after".to_string()),
        "a file the stack rewrote never came home; codegen over a file ulak itself \
         put there is exactly what the down leg is for:\n{said}"
    );

    for gone in ["deleted-mid-pull.txt", "dir-removed-mid-pull"] {
        assert!(
            server
                .ssh(&format!("test ! -e {remote_dir}/site/{gone}"))
                .status
                .success(),
            "the deletion of {gone} never reached the server: {}",
            String::from_utf8_lossy(&server.ssh(&format!("ls -laR {remote_dir}/site")).stdout)
        );
    }
}

fn scenario_dry_run_touches_nothing(server: &TestServer, ws: &Workspace, remote_dir: &str) {
    ws.write("newfile.txt", "not-yet");
    let born = "dry-run-server-born.txt";
    assert!(
        server
            .ssh(&format!("printf made-there > {remote_dir}/{born}"))
            .status
            .success()
    );
    let cache = format!("{remote_dir}/../.baseline/fingerprints.json");
    let cached = || server.ssh(&format!("cat {cache} 2>/dev/null")).stdout;
    let before = cached();
    let out = ws
        .ulak(server)
        .args(["sync", "--dry-run"])
        .assert()
        .success();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).to_string();
    assert!(stderr.contains("would sync"), "dry-run wording:\n{stderr}");
    assert!(stderr.contains("+ newfile.txt"), "the upload:\n{stderr}");
    assert!(
        stderr.contains(&format!("< {born}")),
        "the download:\n{stderr}"
    );
    assert!(
        server
            .ssh(&format!("test ! -e {remote_dir}/newfile.txt"))
            .status
            .success(),
        "dry-run must not touch the server"
    );
    assert!(
        !ws.project.join(born).exists(),
        "dry-run must not bring a file home"
    );
    assert_eq!(cached(), before, "dry-run wrote the server's digest cache");
    std::fs::remove_file(ws.project.join("newfile.txt")).unwrap();
    assert!(
        server
            .ssh(&format!("rm -f {remote_dir}/{born}"))
            .status
            .success()
    );
}

#[test]
fn an_unclaimed_workspace_is_not_decided_by_a_machine() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    // The stall shim is the server's; see `TestServer::exclusive_sync`.
    let _solo = TestServer::exclusive_sync();
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    ws.write("site/index.html", "claimed-by-this-machine");
    ws.ulak(&server).arg("sync").assert().success();

    let id = ws
        .workspace_ids()
        .first()
        .cloned()
        .expect("a synced workspace");
    let remote_root = ws.remote_workspace_root(&id);
    let claim = ws.workspaces_dir().join(&id).join("uuid");
    assert!(
        claim.is_file(),
        "the first sync must have claimed the workspace"
    );

    std::fs::remove_dir_all(ws.workspaces_dir().join(&id)).unwrap();

    // A test has no terminal, like the service.
    let out = ws.ulak(&server).arg("sync").output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "a machine that cannot ask must not proceed:\n{said}"
    );
    assert!(
        said.contains("left no record"),
        "it has to say what it found:\n{said}"
    );
    assert!(
        said.contains("in a terminal"),
        "and where the answer comes from:\n{said}"
    );
    assert!(
        !ws.workspaces_dir().join(&id).join("uuid").is_file(),
        "nothing may be decided on the owner's behalf"
    );

    assert!(
        server
            .ssh(&format!("test -f {remote_root}/manifest.json"))
            .status
            .success(),
        "the workspace must survive a refusal"
    );

    // By hand: `forget_on_server` reads ids from the state directory this scenario erased.
    server.ssh(&format!("rm -rf {remote_root}"));
    if let Some(namespace) = ws.workspace_namespace() {
        server.ssh(&format!(
            "rmdir .ulak/workspaces/{namespace} 2>/dev/null || true"
        ));
    }
}

// Both destinations reach the same fixture account; the remote root is snapshotted and
// restored between them, giving each an independent filesystem.
#[test]
fn each_destination_retires_only_its_own_synced_files() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let _solo = TestServer::exclusive_sync();
    let ws = Workspace::new();
    let destination_a = server.alias.clone();
    let who = server.ssh("id -un");
    assert!(who.status.success(), "cannot identify the fixture SSH user");
    let user = String::from_utf8_lossy(&who.stdout).trim().to_string();
    let destination_b = format!("{user}@{}", server.alias);
    assert_ne!(destination_a, destination_b);
    ws.write("owned.txt", "the stale bytes must never come home\n");
    ws.set_host(&destination_a);

    let first = ws.ulak(&server).arg("sync").output().unwrap();
    assert!(
        first.status.success(),
        "server A sync failed:\n{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let remote_dir = extract_remote_dir(&String::from_utf8_lossy(&first.stderr))
        .expect("sync reports its remote directory");
    let remote_root = remote_dir
        .rsplit_once('/')
        .map(|(root, _)| root.to_string())
        .expect("the project directory sits below the workspace root");
    let mut cleanup = RemotePathCleanup::new(&server);
    cleanup.remember(remote_root.clone());
    let snapshot_a = cleanup.remember(format!("{remote_root}-destination-a"));
    let snapshot_b = cleanup.remember(format!("{remote_root}-destination-b"));
    let remote_file = format!("{remote_dir}/owned.txt");
    let initial = server.ssh(&format!("cat {remote_file}"));
    assert_eq!(initial.stdout, b"the stale bytes must never come home\n");
    assert!(
        server
            .ssh(&format!("cp -a {remote_root} {snapshot_a}"))
            .status
            .success(),
        "cannot snapshot destination A"
    );

    server.ssh(&format!("rm -rf {remote_root}"));
    ws.set_host(&destination_b);
    let second = ws.ulak(&server).arg("sync").output().unwrap();
    assert!(
        second.status.success(),
        "server B sync failed:\n{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(
        server
            .ssh(&format!("cp -a {remote_root} {snapshot_b}"))
            .status
            .success(),
        "cannot snapshot destination B"
    );

    std::fs::remove_file(ws.project.join("owned.txt")).unwrap();

    server.ssh(&format!(
        "rm -rf {remote_root} && cp -a {snapshot_a} {remote_root}"
    ));
    ws.set_host(&destination_a);
    let delete_a = ws.ulak(&server).arg("sync").output().unwrap();
    assert!(
        delete_a.status.success(),
        "server A deletion failed:\n{}",
        String::from_utf8_lossy(&delete_a.stderr)
    );
    assert!(
        server
            .ssh(&format!("test ! -e {remote_file}"))
            .status
            .success(),
        "destination A kept bytes it confirmed deleting"
    );

    server.ssh(&format!(
        "rm -rf {remote_root} && cp -a {snapshot_b} {remote_root}"
    ));
    ws.set_host(&destination_b);
    let delete_b = ws.ulak(&server).arg("sync").output().unwrap();
    assert!(
        delete_b.status.success(),
        "server B deletion failed:\n{}",
        String::from_utf8_lossy(&delete_b.stderr)
    );
    assert!(
        !ws.project.join("owned.txt").exists(),
        "destination B's stale bytes were pulled back into the checkout: {:?}",
        std::fs::read(ws.project.join("owned.txt"))
    );
    let final_remote = server.ssh(&format!(
        "if test -e {remote_file}; then cat {remote_file}; else printf ABSENT; fi"
    ));
    assert_eq!(
        final_remote.stdout, b"ABSENT",
        "destination B did not retire its own stale bytes"
    );
}

// The footprint cache is cleared on purpose: `resolve` only runs on a cold cache.
#[test]
fn two_ulaks_resolving_at_once_do_not_erase_each_other() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    // The stall shim is the server's; see `TestServer::exclusive_sync`.
    let _solo = TestServer::exclusive_sync();
    let server = &*server;
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    ws.write("site/index.html", "resolved-by-four-at-once");
    let out = ws.ulak(server).arg("sync").output().unwrap();
    assert!(
        out.status.success(),
        "the first sync must work:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let remote_dir = extract_remote_dir(&String::from_utf8_lossy(&out.stderr))
        .expect("no remote dir in the sync's output");
    let ws = &ws;
    let remote_dir = remote_dir.as_str();

    let cache = ws.home.join(".local/state/ulak/footprints");
    std::fs::remove_dir_all(&cache).ok();

    // Staggered: resolves started together stay in step and never collide. The race needs a
    // latecomer emptying the directory while another sits between rsync and `compose config`.
    let mut running: Vec<std::process::Child> = Vec::new();
    for i in 0..4 {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_millis(400));
        }
        running.push(
            ws.ulak_raw(server)
                .arg("status")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("spawn ulak status"),
        );
    }

    let mut broke: Vec<String> = Vec::new();
    for (i, child) in running.into_iter().enumerate() {
        let out = child.wait_with_output().expect("wait for ulak status");
        if !out.status.success() {
            broke.push(format!(
                "#{i} exited {:?}:\n{}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
    }
    assert!(
        broke.is_empty(),
        "{} of 4 concurrent resolves failed — they are emptying one \
         another's bootstrap directory:\n{}",
        broke.len(),
        broke.join("\n")
    );

    // From `remote_dir`, not `workspace_ids()`: `read_dir` order is unspecified.
    let hash_dir = remote_dir
        .rsplit_once('/')
        .map(|(d, _)| d)
        .unwrap_or(remote_dir);
    let left = server.ssh(&format!("ls -d {hash_dir}/bootstrap* 2>/dev/null | wc -l"));
    assert_eq!(
        String::from_utf8_lossy(&left.stdout).trim(),
        "0",
        "a successful resolve clears the directory it made"
    );

    server.ssh(&format!("rm -rf {hash_dir}"));
}

// Same length and wire mtime, different bytes: rsync's quick check cannot tell them apart.
#[test]
fn a_same_size_save_in_the_same_second_still_reaches_the_server() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let _solo = TestServer::exclusive_sync();
    let server = &*server;
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    let page = ws.project.join("site/index.html");
    let first = "<h1>same-second-a</h1>";
    let second = "<h1>same-second-b</h1>";
    assert_eq!(first.len(), second.len());
    ws.write("site/index.html", first);
    let out = ws.ulak(server).arg("sync").output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let remote_dir = extract_remote_dir(&String::from_utf8_lossy(&out.stderr)).unwrap();
    let stamped = server.ssh(&format!("stat -c %Y {remote_dir}/site/index.html 2>/dev/null || stat -f %m {remote_dir}/site/index.html"));
    assert!(stamped.status.success(), "the server holds the first push");
    let wire_second: u64 = String::from_utf8(stamped.stdout)
        .unwrap()
        .trim()
        .parse()
        .expect("the server's mtime in whole seconds");
    let written = Duration::new(wire_second, 999_999_999);

    // `touch -t` is POSIX; `date` epoch conversion differs, hence the GNU/BSD alternatives.
    let retime = server.ssh(&format!(
        "stamp=$(date -u -d @{wire_second} +%Y%m%d%H%M.%S 2>/dev/null || date -u -r {wire_second} +%Y%m%d%H%M.%S) && TZ=UTC touch -m -t \"$stamp\" {remote_dir}/site/index.html"
    ));
    assert!(
        retime.status.success(),
        "cannot set the remote fixture mtime: {}",
        String::from_utf8_lossy(&retime.stderr)
    );
    ws.write("site/index.html", second);
    std::fs::File::open(&page)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + written)
        .unwrap();
    let remote_says = || {
        String::from_utf8(
            server
                .ssh(&format!("cat {remote_dir}/site/index.html"))
                .stdout,
        )
        .unwrap()
    };
    assert_eq!(
        remote_says(),
        first,
        "the server must still hold different bytes"
    );
    let stamped = server.ssh(&format!("stat -c %Y {remote_dir}/site/index.html 2>/dev/null || stat -f %m {remote_dir}/site/index.html"));
    assert!(stamped.status.success());
    assert_eq!(
        String::from_utf8(stamped.stdout)
            .unwrap()
            .trim()
            .parse::<u64>()
            .unwrap(),
        wire_second
    );
    assert_eq!(
        std::fs::metadata(&page)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
        wire_second
    );
    ws.ulak(server).arg("sync").assert().success();
    assert_eq!(
        remote_says(),
        second,
        "the checksum catch-up must send bytes hidden by size and whole-second mtime"
    );
    assert_eq!(std::fs::read_to_string(&page).unwrap(), second);
    ws.forget_on_server(server);
}

#[test]
fn a_declared_identity_lets_a_wiped_runner_sync_again() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = Workspace::new();
    let uuid = "e2e-declared-identity-9f2c";
    let namespace = "e2e-declared-identity";

    // Name a server first, or the run fails before reaching the ownership question.
    ws.ulak(&server)
        .args(["init", &server.alias])
        .assert()
        .success();

    ws.write("site/index.html", "run-one");
    let first = ws
        .ulak(&server)
        .arg("sync")
        .env("ULAK_WORKSPACE_NAMESPACE", namespace)
        .env("ULAK_WORKSPACE_UUID", uuid)
        .assert()
        .success();
    let stderr = String::from_utf8_lossy(&first.get_output().stderr).to_string();
    let remote_dir =
        extract_remote_dir(&stderr).unwrap_or_else(|| panic!("no remote dir in output:\n{stderr}"));

    let wipe = || {
        std::fs::remove_dir_all(ws.home.join(".local/state")).expect("a state directory to wipe")
    };
    wipe();

    ws.write("site/index.html", "run-two");
    ws.ulak(&server)
        .arg("sync")
        .env("ULAK_WORKSPACE_NAMESPACE", namespace)
        .env("ULAK_WORKSPACE_UUID", uuid)
        .assert()
        .success();

    let cat = server.ssh(&format!("cat {remote_dir}/site/index.html"));
    assert_eq!(
        String::from_utf8_lossy(&cat.stdout).trim(),
        "run-two",
        "the second run must reach the SAME workspace, not a new one"
    );

    wipe();
    let refused = ws
        .ulak(&server)
        .arg("sync")
        .env("ULAK_WORKSPACE_NAMESPACE", namespace)
        .assert()
        .failure();
    let said = String::from_utf8_lossy(&refused.get_output().stderr).to_string();
    assert!(
        said.contains("already exists"),
        "expected the ownership refusal, got:\n{said}"
    );

    server.ssh(&format!("rm -rf .ulak/workspaces/{namespace}"));
}

#[test]
fn a_deleted_file_the_server_changed_comes_back_and_the_sync_goes_on() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = Workspace::new();
    ws.write("edited-on-server.txt", "agreed\n");
    ws.write("gone.txt", "delete me\n");
    ws.set_host(&server.alias);

    let first = ws.ulak(&server).arg("sync").output().unwrap();
    assert!(
        first.status.success(),
        "first sync failed:\n{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let remote_dir = extract_remote_dir(&String::from_utf8_lossy(&first.stderr))
        .expect("sync reports its remote directory");
    let mut cleanup = RemotePathCleanup::new(&server);
    cleanup.remember(remote_dir.clone());

    let edited = format!("{remote_dir}/edited-on-server.txt");
    assert!(
        server
            .ssh(&format!("printf 'server edit\\n' > {edited}"))
            .status
            .success(),
        "cannot edit the file on the server"
    );
    std::fs::remove_file(ws.project.join("edited-on-server.txt")).unwrap();
    std::fs::remove_file(ws.project.join("gone.txt")).unwrap();

    let second = ws.ulak(&server).arg("sync").output().unwrap();
    let said = String::from_utf8_lossy(&second.stderr);
    assert!(second.status.success(), "the sync must go on:\n{said}");
    // The pull's `↓` line names the file too, so match the warning's own words.
    assert!(
        said.contains(
            "edited-on-server.txt changed on the server after it was last synced, \
             so your deletion was not applied"
        ),
        "the warning names the file:\n{said}"
    );
    assert_eq!(
        std::fs::read(ws.project.join("edited-on-server.txt")).unwrap(),
        b"server edit\n",
        "the server's copy comes home"
    );
    assert_eq!(
        server.ssh(&format!("cat {edited}")).stdout,
        b"server edit\n",
        "the server's copy was not deleted"
    );
    assert!(
        !server
            .ssh(&format!("test -e {remote_dir}/gone.txt"))
            .status
            .success(),
        "every other deletion still happens"
    );

    std::fs::remove_file(ws.project.join("edited-on-server.txt")).unwrap();
    let third = ws.ulak(&server).arg("sync").output().unwrap();
    let said = String::from_utf8_lossy(&third.stderr);
    assert!(third.status.success(), "the third sync failed:\n{said}");
    assert!(
        !server.ssh(&format!("test -e {edited}")).status.success(),
        "the second deletion never reached the server:\n{said}"
    );
    assert!(
        !ws.project.join("edited-on-server.txt").exists(),
        "the deleted file came back:\n{said}"
    );

    // The project name is this scenario's own, so nothing else is stopped.
    ws.write("edited-under-compose.txt", "agreed\n");
    let fourth = ws.ulak(&server).arg("sync").output().unwrap();
    assert!(
        fourth.status.success(),
        "{}",
        String::from_utf8_lossy(&fourth.stderr)
    );
    let composed = format!("{remote_dir}/edited-under-compose.txt");
    assert!(
        server
            .ssh(&format!("printf 'server edit\\n' > {composed}"))
            .status
            .success(),
        "cannot edit the file on the server"
    );
    std::fs::remove_file(ws.project.join("edited-under-compose.txt")).unwrap();
    let compose = || {
        ws.ulak(&server)
            .args(["docker", "compose", "-p", "ulak-e2e-comes-back", "stop"])
            .output()
            .unwrap()
    };
    let spared = compose();
    let said = String::from_utf8_lossy(&spared.stderr);
    assert!(spared.status.success(), "the passthrough failed:\n{said}");
    assert!(
        said.contains("edited-under-compose.txt changed on the server after it was last synced"),
        "the warning names the file:\n{said}"
    );
    assert_eq!(
        std::fs::read(ws.project.join("edited-under-compose.txt")).unwrap(),
        b"server edit\n",
        "the server's copy comes home in the passthrough's own pull"
    );
    std::fs::remove_file(ws.project.join("edited-under-compose.txt")).unwrap();
    let again = compose();
    let said = String::from_utf8_lossy(&again.stderr);
    assert!(again.status.success(), "the passthrough failed:\n{said}");
    assert!(
        !server.ssh(&format!("test -e {composed}")).status.success(),
        "the second deletion never reached the server:\n{said}"
    );
    assert!(
        !ws.project.join("edited-under-compose.txt").exists(),
        "the deleted file came back:\n{said}"
    );
}
