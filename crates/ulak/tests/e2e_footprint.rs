mod common;

use common::{TestServer, Workspace};

const IMAGE: &str = "alpine:3.20";

fn footprint_workspace(server: &TestServer) -> Workspace {
    server.needs_image(IMAGE);
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    ws
}

// An ssh session lands in `$HOME`, so a forwarded `-v ./app:/app` would read this
// decoy, or an empty directory docker silently creates.
fn plant_a_decoy(server: &TestServer, rel: &str, body: &str) {
    let out = server.ssh(&format!(
        "set -e; mkdir -p \"$(dirname ~/{rel})\"; printf %s {body} > ~/{rel}",
        body = q(body),
    ));
    assert!(
        out.status.success(),
        "could not plant the decoy ~/{rel} on the server: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// Asserted too: a sync that overwrote the decoy would pass the content check wrongly.
fn decoy_says(server: &TestServer, rel: &str) -> String {
    let out = server.ssh(&format!("cat ~/{rel} 2>/dev/null"));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

// The backend may be a real host: `rmdir`, not `rm -rf`, for paths docker may have
// created, so only an empty directory can go.
struct RemoteCleanup<'a> {
    server: &'a TestServer,
    containers: Vec<String>,
    volumes: Vec<String>,
    decoys: Vec<String>,
    docker_made: Vec<String>,
}

impl RemoteCleanup<'_> {
    fn new(server: &TestServer) -> RemoteCleanup<'_> {
        RemoteCleanup {
            server,
            containers: Vec::new(),
            volumes: Vec::new(),
            decoys: Vec::new(),
            docker_made: Vec::new(),
        }
    }
}

impl Drop for RemoteCleanup<'_> {
    fn drop(&mut self) {
        let mut removals: Vec<String> = Vec::new();
        removals.extend(self.containers.iter().map(|c| format!("docker rm -f {c}")));
        removals.extend(
            self.volumes
                .iter()
                .map(|v| format!("docker volume rm -f {v}")),
        );
        removals.extend(self.decoys.iter().map(|d| format!("rm -rf ~/{d}")));
        removals.extend(self.docker_made.iter().map(|d| format!("rmdir ~/{d}")));
        // Forgiven one at a time: a single `|| true` would hide a real failure.
        let script = removals
            .iter()
            .map(|r| format!("{r} >/dev/null 2>&1 || true"))
            .collect::<Vec<_>>()
            .join("; ");
        self.server.ssh(&script);
    }
}

#[test]
fn a_relative_bind_source_is_this_machines_directory_and_not_the_servers() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = footprint_workspace(&server);
    let dir = unique("app");
    let mut cleanup = RemoteCleanup::new(&server);
    cleanup.decoys.push(dir.clone());

    ws.write(&format!("{dir}/marker.txt"), "LOCAL-APP\n");
    plant_a_decoy(&server, &format!("{dir}/marker.txt"), "SERVER-DECOY\n");

    let out = ws
        .ulak(&server)
        .args(["docker", "run", "--rm", "-v"])
        .arg(format!("./{dir}:/app:ro"))
        .args([IMAGE, "cat", "/app/marker.txt"])
        .output()
        .unwrap();
    assert_run(&out, "run -v ./<dir>:/app");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "LOCAL-APP\n",
        "the container read the wrong machine's file; the server's own copy of \
         ~/{dir}/marker.txt holds {:?}",
        decoy_says(&server, &format!("{dir}/marker.txt"))
    );
    assert_eq!(
        decoy_says(&server, &format!("{dir}/marker.txt")),
        "SERVER-DECOY\n",
        "the sync wrote over the server's login directory instead of the workspace"
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_dotfile_bind_source_is_a_path_and_not_a_volume_name() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = footprint_workspace(&server);
    // A dotfile only this test uses, so the decoy is safe to plant on a real host.
    let dotfile = format!(".{}", unique("decoyrc"));
    let mut cleanup = RemoteCleanup::new(&server);
    cleanup.decoys.push(dotfile.clone());
    // Docker creates a missing bind source, so a regression leaves an empty `.env` dir.
    cleanup.docker_made.push(".env".into());

    ws.write(&dotfile, "LOCAL-DOTFILE\n");
    ws.write(".env", "PROBE=LOCAL-ENV\n");
    plant_a_decoy(&server, &dotfile, "SERVER-DOTFILE-DECOY\n");

    let out = ws
        .ulak(&server)
        .args(["docker", "run", "--rm", "-v"])
        .arg(format!("{dotfile}:/probe/dotfile:ro"))
        .args(["-v", ".env:/probe/dotenv:ro"])
        .args([IMAGE, "cat", "/probe/dotfile", "/probe/dotenv"])
        .output()
        .unwrap();
    assert_run(
        &out,
        "run -v <dotfile>:/probe/dotfile -v .env:/probe/dotenv",
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "LOCAL-DOTFILE\nPROBE=LOCAL-ENV\n",
        "a dotfile bind source was read as a named volume and the command forwarded blind; \
         the server's own {dotfile} holds {:?}",
        decoy_says(&server, &dotfile)
    );
    assert_eq!(
        decoy_says(&server, &dotfile),
        "SERVER-DOTFILE-DECOY\n",
        "the sync wrote over the server's login directory instead of the workspace"
    );

    for (name, body) in [
        (dotfile.as_str(), "LOCAL-DOTFILE\n"),
        (".env", "PROBE=LOCAL-ENV\n"),
    ] {
        assert_eq!(
            remote_read(&ws, &server, name),
            body,
            "{name} never travelled — it was taken for daemon state, not a path"
        );
    }

    ws.forget_on_server(&server);
}

#[test]
fn a_mount_flag_bind_source_travels_like_a_dash_v_one() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = footprint_workspace(&server);
    let dir = unique("mounted");
    let mut cleanup = RemoteCleanup::new(&server);
    cleanup.decoys.push(dir.clone());

    ws.write(&format!("{dir}/marker.txt"), "LOCAL-MOUNT\n");
    plant_a_decoy(&server, &format!("{dir}/marker.txt"), "SERVER-DECOY\n");

    let out = ws
        .ulak(&server)
        .args(["docker", "run", "--rm", "--mount"])
        .arg(format!("type=bind,source=./{dir},target=/app,readonly"))
        .args([IMAGE, "cat", "/app/marker.txt"])
        .output()
        .unwrap();
    assert_run(&out, "run --mount type=bind,source=./<dir>");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "LOCAL-MOUNT\n",
        "`--mount type=bind` read the wrong machine; the server's copy holds {:?}",
        decoy_says(&server, &format!("{dir}/marker.txt"))
    );

    ws.forget_on_server(&server);
}

#[test]
fn an_env_file_is_read_here_and_its_values_reach_the_container() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = footprint_workspace(&server);
    let file = format!("{}.env", unique("probe"));
    let mut cleanup = RemoteCleanup::new(&server);
    cleanup.decoys.push(file.clone());

    ws.write(&file, "PROBE=LOCAL-ENV-FILE\n");
    plant_a_decoy(&server, &file, "PROBE=SERVER-DECOY\n");

    let out = ws
        .ulak(&server)
        .args(["docker", "run", "--rm", "--env-file", &file])
        .args([IMAGE, "printenv", "PROBE"])
        .output()
        .unwrap();
    assert_run(&out, "run --env-file <file>");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "LOCAL-ENV-FILE\n",
        "the env file was read on the server; its copy there holds {:?}",
        decoy_says(&server, &file)
    );

    ws.forget_on_server(&server);
}

#[test]
fn what_the_container_wrote_into_a_bind_mount_comes_home() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = footprint_workspace(&server);
    let dir = unique("out");

    // Must exist locally first: a missing bind source earns no filter rule either way.
    ws.write(&format!("{dir}/.keep"), "");

    let out = ws
        .ulak(&server)
        .args(["docker", "run", "--rm", "-v"])
        .arg(format!("./{dir}:/out"))
        .args([IMAGE, "sh", "-c", "echo MADE-ON-THE-SERVER > /out/made.txt"])
        .output()
        .unwrap();
    assert_run(&out, "run -v ./<dir>:/out");

    let landed = ws.project.join(format!("{dir}/made.txt"));
    let got = std::fs::read_to_string(&landed).unwrap_or_else(|e| {
        panic!(
            "what the container wrote never came home ({e}); {} holds {:?}",
            landed.display(),
            siblings(&landed)
        )
    });
    assert_eq!(got, "MADE-ON-THE-SERVER\n");

    ws.forget_on_server(&server);
}

#[test]
fn an_absolute_path_outside_the_workspace_stays_the_servers_own() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = footprint_workspace(&server);
    let outside = format!("/tmp/{}", unique("server-owned"));
    let made = server.ssh(&format!(
        "set -e; mkdir -p {d}; printf 'SERVER-OWNED\\n' > {d}/marker.txt",
        d = q(&outside),
    ));
    assert!(
        made.status.success(),
        "could not make the server-side directory: {}",
        String::from_utf8_lossy(&made.stderr)
    );
    struct ServerDir<'a>(&'a TestServer, String);
    impl Drop for ServerDir<'_> {
        fn drop(&mut self) {
            self.0.ssh(&format!("rm -rf {}", q(&self.1)));
        }
    }
    let _made = ServerDir(&server, outside.clone());

    let out = ws
        .ulak(&server)
        .args(["docker", "run", "--rm", "-v"])
        .arg(format!("{outside}:/srv:ro"))
        .args([IMAGE, "cat", "/srv/marker.txt"])
        .output()
        .unwrap();
    assert_run(&out, "run -v /abs/outside:/srv");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "SERVER-OWNED\n",
        "an absolute path outside the workspace must stay the server's own"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("is resolved on the server, not here"),
        "the user has to be told which machine answered, got:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !std::path::Path::new(&outside).exists(),
        "{outside} was created on THIS machine, so the path was read as local after all"
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_named_volume_is_daemon_state_and_nothing_local() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = footprint_workspace(&server);
    let volume = unique("vol");
    let mut cleanup = RemoteCleanup::new(&server);
    cleanup.volumes.push(volume.clone());

    let out = ws
        .ulak(&server)
        .args(["docker", "run", "--rm", "-v"])
        .arg(format!("{volume}:/data"))
        .args([IMAGE, "sh", "-c", "echo IN-VOLUME > /data/v.txt"])
        .output()
        .unwrap();
    assert_run(&out, "run -v <volume>:/data");

    assert!(
        server
            .ssh(&format!("docker volume inspect {} >/dev/null", q(&volume)))
            .status
            .success(),
        "a bare source is a named volume on the remote daemon, and there is none called {volume}"
    );
    assert!(
        !ws.project.join(&volume).exists(),
        "a named volume became a directory in the project"
    );
    let listing = remote_listing(&ws, &server);
    assert!(
        !listing.lines().any(|l| l == volume),
        "a named volume became a directory in the remote workspace:\n{listing}"
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_created_container_leaves_its_id_file_on_this_machine() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = footprint_workspace(&server);
    let name = unique("created");
    let dir = unique("ctx");
    let mut cleanup = RemoteCleanup::new(&server);
    cleanup.containers.push(name.clone());

    ws.write(&format!("{dir}/marker.txt"), "LOCAL-CREATE\n");

    let out = ws
        .ulak(&server)
        .args([
            "docker",
            "create",
            "--name",
            &name,
            "--cidfile",
            "cid.txt",
            "-v",
        ])
        .arg(format!("./{dir}:/app:ro"))
        .args([IMAGE, "cat", "/app/marker.txt"])
        .output()
        .unwrap();
    assert_run(&out, "create --cidfile cid.txt");

    let here = std::fs::read_to_string(ws.project.join("cid.txt")).unwrap_or_else(|e| {
        panic!(
            "the container id file never came home ({e}); the project holds {:?}",
            siblings(&ws.project.join("cid.txt"))
        )
    });
    let theirs = server.ssh(&format!(
        "docker container inspect --format '{{{{.Id}}}}' {}",
        q(&name)
    ));
    assert_eq!(
        here.trim(),
        String::from_utf8_lossy(&theirs.stdout).trim(),
        "the id file names a container the remote daemon does not have"
    );

    let state = server.ssh(&format!(
        "docker container inspect --format '{{{{.State.Status}}}}' {}",
        q(&name)
    ));
    assert_eq!(
        String::from_utf8_lossy(&state.stdout).trim(),
        "created",
        "`docker create` started the container"
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_run_that_only_names_a_cidfile_still_claims_the_workspace() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = footprint_workspace(&server);
    let name = unique("cidonly");
    let mut cleanup = RemoteCleanup::new(&server);
    cleanup.containers.push(name.clone());

    let out = ws
        .ulak(&server)
        .args(["docker", "create", "--name", &name, "--cidfile", "only.cid"])
        .args([IMAGE, "true"])
        .output()
        .unwrap();
    assert_run(&out, "create --cidfile with nothing to sync");

    let here = std::fs::read_to_string(ws.project.join("only.cid")).unwrap_or_else(|e| {
        panic!(
            "the container id file never came home ({e}); the project holds {:?}",
            siblings(&ws.project.join("only.cid"))
        )
    });
    let theirs = server.ssh(&format!(
        "docker container inspect --format '{{{{.Id}}}}' {}",
        q(&name)
    ));
    assert_eq!(here.trim(), String::from_utf8_lossy(&theirs.stdout).trim());

    let ids = ws.workspace_ids();
    assert!(
        !ids.is_empty(),
        "no workspace state to check, so the assertion below would pass on nothing"
    );
    for id in ids {
        let root = ws.remote_workspace_root(&id);
        let seen = server.ssh(&format!(
            "test -f {root}/manifest.json && echo yes || echo no"
        ));
        assert_eq!(
            String::from_utf8_lossy(&seen.stdout).trim(),
            "yes",
            "the workspace was written into without its manifest ever being read"
        );
    }

    ws.forget_on_server(&server);
}

// Docker makes no directory for `--cidfile` and refuses (exit 127) when it is missing.
#[test]
fn a_cidfile_with_no_directory_here_refuses_before_a_container_exists() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = footprint_workspace(&server);
    let name = unique("nocidpath");
    let mut cleanup = RemoteCleanup::new(&server);
    cleanup.containers.push(name.clone());

    let out = ws
        .ulak(&server)
        .args(["docker", "run", "--rm", "--name", &name])
        .args(["--cidfile", "nosuchdir/id.cid", IMAGE, "true"])
        .output()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success(),
        "the run reported success for a file it could not write:\n{said}"
    );
    assert!(
        said.contains("nosuchdir"),
        "the refusal has to name the directory:\n{said}"
    );

    let seen = server.ssh(&format!(
        "docker ps -a --filter name={} --format '{{{{.Names}}}}'",
        q(&name)
    ));
    assert!(
        String::from_utf8_lossy(&seen.stdout).trim().is_empty(),
        "a container docker would never have created is on the server"
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_run_that_names_nothing_local_still_lands_on_the_remote_daemon() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = footprint_workspace(&server);
    let name = unique("plain");
    let mut cleanup = RemoteCleanup::new(&server);
    cleanup.containers.push(name.clone());

    ws.ulak(&server)
        .args(["docker", "run", "--name", &name, IMAGE, "true"])
        .assert()
        .success();
    assert!(
        server
            .ssh(&format!("docker container inspect {} >/dev/null", q(&name)))
            .status
            .success(),
        "the remote daemon has no container called {name}"
    );
    assert!(
        !std::process::Command::new("docker")
            .args(["container", "inspect", &name])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false),
        "{name} was created on the LOCAL daemon, so the run never left this machine"
    );

    let out = ws
        .ulak(&server)
        .args(["docker", "run", "--rm", IMAGE, "sh", "-c", "exit 7"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(7),
        "`ulak docker run … 'exit 7'` must exit 7, got {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );

    ws.forget_on_server(&server);
}

// Prefix, pid (two checkouts, one host) and counter (two scenarios, one process).
fn unique(what: &str) -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(
        "ulak-fp-{what}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn assert_run(out: &std::process::Output, what: &str) {
    assert!(
        out.status.success(),
        "`ulak docker {what}` failed with {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn remote_read(ws: &Workspace, server: &TestServer, rel: &str) -> String {
    let ids = ws.workspace_ids();
    let id = ids.first().expect("a workspace was registered");
    let root = ws.remote_workspace_root(id);
    let out = server.ssh(&format!("cat {root}/proj/{rel}"));
    assert!(
        out.status.success(),
        "{rel} is not in the remote workspace either; it holds:\n{}",
        remote_listing(ws, server)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn remote_listing(ws: &Workspace, server: &TestServer) -> String {
    let Some(id) = ws.workspace_ids().first().cloned() else {
        return "(no workspace was registered)".into();
    };
    let root = ws.remote_workspace_root(&id);
    let out = server.ssh(&format!("ls -a {root}/proj 2>&1"));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn siblings(path: &std::path::Path) -> Vec<String> {
    let Some(parent) = path.parent() else {
        return Vec::new();
    };
    std::fs::read_dir(parent)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn q(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', r"'\''"))
}
