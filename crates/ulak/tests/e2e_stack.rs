mod common;

use common::{TestServer, Workspace};

// No Compose file: a harness default would let Compose find what `stack` never asked for.
fn stack_workspace(server: &TestServer) -> Workspace {
    let ws = Workspace::new();
    std::fs::remove_file(ws.project.join("compose.yaml")).unwrap();
    ws.set_host(&server.alias);
    ws
}

fn plant_a_decoy(server: &TestServer, rel: &str, body: &str) {
    // One pair of single quotes: decoys carry newlines and colons.
    let wrote = server.ssh(&format!(
        "set -e; mkdir -p \"$(dirname ~/{rel})\"; printf %s {body} > ~/{rel}",
        body = q(body),
    ));
    assert!(
        wrote.status.success(),
        "could not plant the decoy ~/{rel} on the server: {}",
        String::from_utf8_lossy(&wrote.stderr)
    );
}

// Asserted too: a sync that overwrote the decoy would pass the content check wrongly.
fn decoy_says(server: &TestServer, rel: &str) -> String {
    let out = server.ssh(&format!("cat ~/{rel} 2>/dev/null"));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

struct RemoteCleanup<'a> {
    server: &'a TestServer,
    decoys: Vec<String>,
}

impl RemoteCleanup<'_> {
    fn new(server: &TestServer) -> RemoteCleanup<'_> {
        RemoteCleanup {
            server,
            decoys: Vec::new(),
        }
    }
}

impl Drop for RemoteCleanup<'_> {
    fn drop(&mut self) {
        // Forgiven one at a time: a single `|| true` would hide a real failure.
        let script = self
            .decoys
            .iter()
            .map(|d| format!("rm -rf ~/{d} >/dev/null 2>&1 || true"))
            .collect::<Vec<_>>()
            .join("; ");
        self.server.ssh(&script);
    }
}

#[test]
fn a_stack_config_reads_this_machines_model_and_not_the_servers() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = stack_workspace(&server);
    let dir = unique("model");
    let mut cleanup = RemoteCleanup::new(&server);
    cleanup.decoys.push(dir.clone());

    let model = "services:\n  web:\n    image: alpine:3.20\n    env_file:\n      - ./probe.env\n";
    ws.write(&format!("{dir}/stack.yml"), model);
    ws.write(&format!("{dir}/probe.env"), "PROBE=LOCAL-STACK-MODEL\n");
    // A working decoy: a forwarded command must be able to succeed on it.
    plant_a_decoy(&server, &format!("{dir}/stack.yml"), model);
    plant_a_decoy(&server, &format!("{dir}/probe.env"), "PROBE=SERVER-DECOY\n");

    // Proves the decoy answers from the ssh session's directory, or the scenario below
    // would prove nothing.
    let forwarded = server.ssh(&format!("docker stack config -c {dir}/stack.yml"));
    assert!(
        forwarded.status.success()
            && String::from_utf8_lossy(&forwarded.stdout).contains("SERVER-DECOY"),
        "the decoy is not the answer a forwarded command would get, so this scenario \
         cannot tell the two machines apart:\n{}{}",
        String::from_utf8_lossy(&forwarded.stdout),
        String::from_utf8_lossy(&forwarded.stderr)
    );

    let out = ws
        .ulak(&server)
        .args(["docker", "stack", "config", "-c"])
        .arg(format!("{dir}/stack.yml"))
        .output()
        .unwrap();
    assert_ran(&out, "stack config -c <dir>/stack.yml");
    let printed = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        printed.contains("PROBE: LOCAL-STACK-MODEL"),
        "the stack's env_file was read on the wrong machine; the server's own copy of \
         ~/{dir}/probe.env holds {:?} and docker printed:\n{printed}",
        decoy_says(&server, &format!("{dir}/probe.env"))
    );
    assert!(
        !printed.contains("SERVER-DECOY"),
        "the model came from the server's login directory:\n{printed}"
    );

    assert_eq!(
        decoy_says(&server, &format!("{dir}/probe.env")),
        "PROBE=SERVER-DECOY\n",
        "the sync wrote over the server's login directory instead of the workspace"
    );
    assert_eq!(
        remote_read(&ws, &server, "probe.env"),
        "PROBE=LOCAL-STACK-MODEL\n",
        "the env file never travelled — the stack's footprint did not name it"
    );

    ws.forget_on_server(&server);
}

// Both candidates exist with different bytes, so the only file there cannot be the answer.
#[test]
fn the_first_compose_file_decides_where_a_later_ones_paths_point() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = stack_workspace(&server);
    let dir = unique("twofile");
    let mut cleanup = RemoteCleanup::new(&server);
    cleanup.decoys.push(dir.clone());

    ws.write(
        &format!("{dir}/stack.yml"),
        "services:\n  web:\n    image: alpine:3.20\n",
    );
    ws.write(
        "second.yml",
        "services:\n  web:\n    env_file:\n      - ./second.env\n",
    );
    ws.write(
        &format!("{dir}/second.env"),
        "FROM=THE-FIRST-FILES-DIRECTORY\n",
    );
    ws.write("second.env", "FROM=THE-CWD-WRONG\n");

    let out = ws
        .ulak(&server)
        .args(["docker", "stack", "config", "-c"])
        .arg(format!("{dir}/stack.yml"))
        .args(["-c", "second.yml"])
        .output()
        .unwrap();
    assert_ran(&out, "stack config -c <dir>/stack.yml -c second.yml");
    let printed = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        printed.contains("FROM: THE-FIRST-FILES-DIRECTORY"),
        "a later -c file's relative path was resolved against the wrong directory:\n{printed}"
    );
    assert!(
        !printed.contains("THE-CWD-WRONG"),
        "the second file's env_file was resolved against the cwd:\n{printed}"
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_stack_is_told_which_env_file_will_not_be_read_before_docker_is_cryptic() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = stack_workspace(&server);
    let dir = unique("unread");
    let mut cleanup = RemoteCleanup::new(&server);
    cleanup.decoys.push(dir.clone());

    ws.write(
        &format!("{dir}/stack.yml"),
        "services:\n  web:\n    image: app:${TAG}\n",
    );
    ws.write(&format!("{dir}/.env"), "TAG=1.2.3\n");
    // Fails in a different sentence and can never deploy, even on a real swarm manager.
    plant_a_decoy(
        &server,
        &format!("{dir}/stack.yml"),
        "services:\n  web:\n    image: alpine:3.20\n    env_file:\n      - ./nowhere.env\n",
    );

    let name = unique("stack");
    let out = ws
        .ulak(&server)
        .args(["docker", "stack", "deploy", "-c"])
        .arg(format!("{dir}/stack.yml"))
        .arg(&name)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr).to_string();

    assert!(
        !out.status.success(),
        "`app:${{TAG}}` with nothing to substitute is not a deployable image; it exited {:?}\n{said}",
        out.status.code()
    );
    assert!(
        said.contains("invalid reference format"),
        "docker had to be the one to refuse this, from OUR model — the decoy on the server \
         names a missing env file and would have said something else:\n{said}"
    );
    assert!(
        !said.contains("nowhere.env"),
        "the deploy read the decoy in the server's login directory:\n{said}"
    );
    assert!(
        said.contains(&format!("{dir}/.env"))
            && said.contains("not read when this stack's variables are substituted"),
        "the file that is not going to be read has to be named:\n{said}"
    );
    for advice in ["ssh session", "empty string", "export"] {
        assert!(
            said.contains(advice),
            "naming the file without naming the way out leaves the user with a fact and no \
             move — {advice:?} is missing from:\n{said}"
        );
    }

    let out = ws
        .ulak(&server)
        .args(["docker", "stack", "config", "-c"])
        .arg(format!("{dir}/stack.yml"))
        .output()
        .unwrap();
    assert_ran(&out, "stack config -c <dir>/stack.yml");
    let printed = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        printed.contains("image: 'app:'"),
        "docker substitutes the empty string and prints it without comment; if that has \
         changed, the warning's wording has to change with it:\n{printed}"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not read when this stack's variables"),
        "`config` reads the model the same way `deploy` does, so it owes the same warning:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_stack_that_names_no_compose_file_is_handed_over_untouched() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = stack_workspace(&server);

    let out = ws
        .ulak(&server)
        .args(["docker", "stack", "config"])
        .output()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success(),
        "docker refuses a stack with no -c, and so must the round trip:\n{said}"
    );
    // Case-folded: docker's sentence has changed its first letter between clients.
    assert!(
        said.to_lowercase().contains("specify a compose file"),
        "the complaint has to be docker's own, not one of ours:\n{said}"
    );
    assert!(
        ws.workspace_ids().is_empty(),
        "a command that reads no files resolved a model and claimed a workspace: {:?}",
        ws.workspace_ids()
    );

    ws.forget_on_server(&server);
}

// Prefix, pid (two checkouts, one host) and counter (two scenarios, one process).
fn unique(what: &str) -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(
        "ulak-st-{what}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

fn assert_ran(out: &std::process::Output, what: &str) {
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
    // Globbed: the project directory is named by `Invocation`, not by this test.
    let out = server.ssh(&format!("cat {root}/*/{rel}"));
    assert!(
        out.status.success(),
        "{rel} is not in the remote workspace either; it holds:\n{}",
        String::from_utf8_lossy(&server.ssh(&format!("ls -aR {root} 2>&1")).stdout)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn q(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', r"'\''"))
}
