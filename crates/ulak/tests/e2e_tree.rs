//! Remote assertions check content: a mis-routed command can return an empty table, exit 0.

mod common;

use std::time::{Duration, Instant};

use common::{TestServer, Workspace};

const LOG_MARKER: &str = "ULAK-TREE-LOGS-REACHED-STDOUT";

// A pty on the far side rewrites LF as CRLF; NUL and non-UTF-8 bytes catch lossy round trips.
const BINARY_PAYLOAD: &[u8] = b"first\nsecond\rthird\n\x00\xfe\xff\n";

#[test]
fn the_command_tree_prints_itself_with_no_server_and_no_workspace() {
    let ws = Workspace::new();

    let out = ws.ulak_alone().args(["docker", "--help"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "`ulak docker --help` must exit 0 without a server, got {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    for want in [
        "Usage:  ulak docker COMMAND",
        "Management Commands:",
        "container",
        "compose",
        "(= docker container ls)",
    ] {
        assert!(
            text.contains(want),
            "`ulak docker --help` must mention {want:?}, got:\n{text}"
        );
    }

    let out = ws
        .ulak_alone()
        .args(["docker", "container", "--help"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "`ulak docker container --help` must exit 0 without a server, got {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    for want in [
        "Manage containers",
        "Usage:  ulak docker container COMMAND",
        "prune",
        "exec",
        "logs",
    ] {
        assert!(
            text.contains(want),
            "`ulak docker container --help` must list {want:?}, got:\n{text}"
        );
    }

    for (family, leaf, marker) in [
        ("context", "ls", "[local only]"),
        ("plugin", "create", "[not yet]"),
    ] {
        let out = ws
            .ulak_alone()
            .args(["docker", family, "--help"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(
            out.status.success(),
            "`ulak docker {family} --help` must exit 0 — it is a page, not an attempt"
        );
        let line = text
            .lines()
            .find(|l| l.split_whitespace().next() == Some(leaf))
            .unwrap_or_else(|| panic!("`ulak docker {family} --help` has no {leaf} line:\n{text}"));
        assert!(
            line.contains(marker),
            "`{family} {leaf}` must be marked {marker} on its family page, got: {line:?}"
        );
    }

    for tail in [&["container", "-h"][..], &["help", "container"][..]] {
        let argv = [&["docker"][..], tail].concat();
        let out = ws.ulak_alone().args(&argv).output().unwrap();
        assert!(
            out.status.success(),
            "`ulak docker {}` must print the tree locally, got {:?}\nstderr: {}",
            tail.join(" "),
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("Manage containers"),
            "`ulak docker {}` must print the container family's page",
            tail.join(" ")
        );
    }
}

#[test]
fn every_refusal_names_the_reason_and_the_way_forward() {
    let ws = Workspace::new();

    let said = refusal(&ws, &["docker", "context", "ls"]);
    for want in [
        "not carried to the server",
        "client state",
        "workspace config",
    ] {
        assert!(
            said.contains(want),
            "the context refusal must explain {want:?}, got:\n{said}"
        );
    }

    for spelling in ["-H", "--host"] {
        let said = refusal(&ws, &["docker", spelling, "tcp://x", "ps"]);
        assert!(
            said.contains(&format!("`{spelling}` cannot be forwarded")),
            "`{spelling}` must be refused by name, got:\n{said}"
        );
        assert!(
            said.contains("workspace config"),
            "`{spelling}` must say where the daemon actually comes from, got:\n{said}"
        );
    }

    let said = refusal(&ws, &["docker", "contaner", "ls"]);
    assert!(
        said.contains("no command `contaner`"),
        "the typo must be named, got:\n{said}"
    );
    assert!(
        said.contains("did you mean `ulak docker container`?"),
        "the typo must be offered `container`, got:\n{said}"
    );

    let said = refusal(&ws, &["docker", "network", "creat", "x"]);
    assert!(
        said.contains("`docker network` has no command `creat`")
            && said.contains("did you mean `ulak docker network create`?"),
        "a nested typo must be scoped to its family, got:\n{said}"
    );

    // `-phunter2` hides the value inside the flag's own word, past anything keyed on `=`.
    for spelling in [
        &["-p", "hunter2"][..],
        &["-phunter2"][..],
        &["--password", "hunter2"][..],
        &["--password=hunter2"][..],
    ] {
        let argv = [&["docker", "login", "-u", "someone"][..], spelling].concat();
        let said = refusal(&ws, &argv);
        assert!(
            said.contains("would put your password in an argument list on the server"),
            "`login {}` must be refused, got:\n{said}",
            spelling.join(" ")
        );
        assert!(
            said.contains("--password-stdin"),
            "the refusal must name the safe form, got:\n{said}"
        );
        assert!(
            !said.contains("hunter2"),
            "the refusal must not echo the password back, got:\n{said}"
        );
    }

    let said = refusal(
        &ws,
        &["docker", "buildx", "--builder", "mine", "build", "."],
    );
    assert!(
        said.contains("is a group of commands, and `--builder` is not one of them"),
        "a flag before the command must be named, got:\n{said}"
    );
    assert!(
        said.contains("put it after"),
        "the refusal must say where the flag belongs, got:\n{said}"
    );

    for global in [&["--log-level", "debug"][..], &["-l", "debug"][..]] {
        let argv = [&["docker"][..], global, &["compose", "up"][..]].concat();
        let said = refusal(&ws, &argv);
        assert!(
            said.contains(&format!(
                "`{}` cannot come before `compose`",
                global.join(" ")
            )),
            "`{}` before compose must be refused by name, got:\n{said}",
            global.join(" ")
        );
        assert!(
            said.contains("Compose has its own globals"),
            "the refusal must point at where the flag does belong, got:\n{said}"
        );
    }
}

#[test]
fn a_bind_source_above_the_workspace_is_refused_rather_than_guessed() {
    let ws = Workspace::new();
    // Never dialed: the refusal happens before any connection.
    ws.set_host("ulak-e2e-never-reached");

    let said = refusal(
        &ws,
        &[
            "docker",
            "run",
            "--rm",
            "-v",
            "../elsewhere:/app",
            "alpine:3.20",
            "true",
        ],
    );
    assert!(
        said.contains("outside the workspace"),
        "the refusal must name the reason, got:\n{said}"
    );
    assert!(
        said.contains("name it absolutely or as ~/…"),
        "the refusal must name the way forward, got:\n{said}"
    );
}

// `ui::render_error` prints a catch-all `now` line for every error, so require a step of
// the refusal's own.
fn refusal(ws: &Workspace, args: &[&str]) -> String {
    let out = ws.ulak_alone().args(args).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        !out.status.success(),
        "`ulak {}` must be refused, but it exited {:?}\nstdout: {}",
        args.join(" "),
        out.status.code(),
        String::from_utf8_lossy(&out.stdout)
    );
    names_a_way_forward(&said, &format!("ulak {}", args.join(" ")));
    said
}

// Stderr is a pipe here, so the line arrives unstyled.
fn names_a_way_forward(said: &str, what: &str) {
    let step = said
        .lines()
        .find_map(|l| l.strip_prefix("  now "))
        .unwrap_or_else(|| panic!("`{what}` printed no next step at all:\n{said}"));
    assert!(
        !step.starts_with("run: ulak doctor"),
        "`{what}` fell through to the catch-all next step, which means this refusal carries no \
         guidance of its own:\n{said}"
    );
    assert!(
        !step.trim().is_empty(),
        "`{what}` printed an empty next step:\n{said}"
    );
}

// Every `--filter` and `prune` is scoped to this label: scenarios share the daemon in parallel.
struct Probe<'a> {
    server: &'a TestServer,
    label: String,
    containers: Vec<String>,
    volumes: Vec<String>,
    images: Vec<String>,
}

impl Probe<'_> {
    fn new<'a>(server: &'a TestServer, what: &str) -> Probe<'a> {
        server.needs_image("alpine:3.20");
        Probe {
            server,
            label: format!("ulak.e2e.tree={}-{what}", std::process::id()),
            containers: Vec::new(),
            volumes: Vec::new(),
            images: Vec::new(),
        }
    }

    fn by_label(&self) -> String {
        format!("label={}", self.label)
    }

    fn talker(&mut self) -> String {
        let name = self.name("talker");
        self.containers.push(name.clone());
        let made = self.server.ssh(&format!(
            "docker run -d --name {name} --label {label} alpine:3.20 \
             sh -c 'echo {LOG_MARKER}; sleep 300'",
            label = self.label,
        ));
        assert!(
            made.status.success(),
            "could not create the remote test container: {}",
            String::from_utf8_lossy(&made.stderr)
        );
        name
    }

    fn stopped(&mut self) -> (String, String) {
        let name = self.name("goner");
        self.containers.push(name.clone());
        let made = self.server.ssh(&format!(
            "docker run -d --name {name} --label {label} alpine:3.20 true",
            label = self.label,
        ));
        assert!(
            made.status.success(),
            "could not create the container to be pruned: {}",
            String::from_utf8_lossy(&made.stderr)
        );
        let id = String::from_utf8_lossy(&made.stdout).trim().to_string();
        assert!(!id.is_empty(), "docker run -d printed no container id");
        // `run -d` returns once created and prune skips running containers, so wait for exit.
        self.server.ssh(&format!("docker wait {id} >/dev/null"));
        (name, id)
    }

    fn volume(&mut self) -> String {
        let name = self.name("volume");
        self.volumes.push(name.clone());
        let made = self.server.ssh(&format!(
            "docker volume create --label {label} {name} >/dev/null",
            label = self.label,
        ));
        assert!(
            made.status.success(),
            "could not create the remote test volume: {}",
            String::from_utf8_lossy(&made.stderr)
        );
        name
    }

    // Recorded before creation so a panic in between still cleans it up.
    fn tag(&mut self, what: &str) -> String {
        let tag = format!("{}:test", self.name(what));
        self.images.push(tag.clone());
        tag
    }

    fn name(&self, what: &str) -> String {
        let scope = self.label.split_once('=').map_or("", |(_, v)| v);
        format!("ulak-tree-{what}-{scope}")
    }
}

impl Drop for Probe<'_> {
    fn drop(&mut self) {
        let mut removals: Vec<String> = Vec::new();
        removals.extend(self.containers.iter().map(|c| format!("docker rm -f {c}")));
        removals.extend(
            self.volumes
                .iter()
                .map(|v| format!("docker volume rm -f {v}")),
        );
        removals.extend(
            self.images
                .iter()
                .map(|i| format!("docker image rm -f {i}")),
        );
        // Each removal is forgiven separately so one `|| true` cannot hide a real failure.
        let script = removals
            .iter()
            .map(|r| format!("{r} >/dev/null 2>&1 || true"))
            .collect::<Vec<_>>()
            .join("; ");
        self.server.ssh(&script);
    }
}

fn wired(server: &TestServer) -> Workspace {
    let ws = Workspace::new();
    ws.set_host(&server.alias);
    ws
}

#[test]
fn every_daemon_listing_answers_from_the_remote_daemon() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "listings");
    let talker = probe.talker();
    let volume = probe.volume();
    let by_label = probe.by_label();

    let theirs = server_says(&server, "docker version --format '{{.Server.Version}}'");
    let ours = docker_stdout(
        &ws,
        &server,
        &["version", "--format", "{{.Server.Version}}"],
    );
    assert_eq!(
        ours.trim(),
        theirs,
        "`ulak docker version` must report the REMOTE daemon; the server says \
         {theirs:?} and Ulak said {:?}",
        ours.trim()
    );

    let theirs = server_says(&server, "docker info --format '{{.ServerVersion}}'");
    let ours = docker_stdout(&ws, &server, &["info", "--format", "{{.ServerVersion}}"]);
    assert_eq!(
        ours.trim(),
        theirs,
        "`ulak docker info` must report the REMOTE daemon; the server says \
         {theirs:?} and Ulak said {:?}",
        ours.trim()
    );

    let listed = docker_stdout(
        &ws,
        &server,
        &[
            "container",
            "ls",
            "-a",
            "--filter",
            &by_label,
            "--format",
            "{{.Names}}",
        ],
    );
    assert!(
        listed.lines().any(|l| l == talker),
        "`ulak docker container ls` must list {talker:?}, got:\n{listed}"
    );

    let images = docker_stdout(
        &ws,
        &server,
        &[
            "image",
            "ls",
            "--format",
            "{{.Repository}}:{{.Tag}}",
            "alpine",
        ],
    );
    assert!(
        images.lines().any(|l| l == "alpine:3.20"),
        "`ulak docker image ls` must list alpine:3.20, got:\n{images}"
    );

    let volumes = docker_stdout(&ws, &server, &["volume", "ls", "-q", "--filter", &by_label]);
    assert_eq!(
        volumes.trim(),
        volume,
        "`ulak docker volume ls` must list exactly {volume:?}, got:\n{volumes}"
    );

    let networks = docker_stdout(&ws, &server, &["network", "ls", "--format", "{{.Name}}"]);
    for want in ["bridge", "host", "none"] {
        assert!(
            networks.lines().any(|l| l == want),
            "`ulak docker network ls` must include the built-in {want:?} network, got:\n{networks}"
        );
    }

    let usage = docker_stdout_after_storage_settles(&ws, &server, &["system", "df"]);
    for want in ["RECLAIMABLE", "Images", "Containers", "Local Volumes"] {
        assert!(
            usage.contains(want),
            "`ulak docker system df` must report {want:?}, got:\n{usage}"
        );
    }

    ws.forget_on_server(&server);
}

/// A daemon command syncs nothing, so a server is all it needs: no
/// `ulak.toml`, no workspace. Reported against 0.3.1 with `ULAK_HOST` set
/// and no config file — `ulak docker compose ps` answered from the server
/// while `ulak docker ps` beside it said "no Ulak workspace … run: ulak
/// init", the one step a read-only checkout cannot take.
///
/// The other half is what must NOT follow from that: reaching the server
/// mints no workspace namespace and leaves no workspace state, and a
/// command that syncs files still refuses until a boundary says which
/// bytes are its own.
#[test]
fn a_daemon_command_needs_a_server_and_no_workspace() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    // `Workspace::new` writes a compose file and no Ulak config at all.
    let ws = Workspace::new();
    let version = ["docker", "version", "--format", "{{.Server.Version}}"];
    let theirs = server_says(&server, "docker version --format '{{.Server.Version}}'");

    let by_variable = ws
        .ulak(&server)
        .env("ULAK_HOST", &server.alias)
        .args(version)
        .output()
        .unwrap();
    let by_flag = ws
        .ulak(&server)
        .env_remove("ULAK_HOST")
        .args(["--host", server.alias.as_str()])
        .args(version)
        .output()
        .unwrap();
    for (how, out) in [("ULAK_HOST", &by_variable), ("--host", &by_flag)] {
        assert!(
            out.status.success(),
            "`ulak docker version` with {how} and no config file failed with {:?}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            theirs,
            "with {how} the REMOTE daemon must answer"
        );
    }
    assert_eq!(
        ws.workspace_namespace(),
        None,
        "a command that syncs nothing must not mint a workspace namespace"
    );
    assert!(
        ws.workspace_ids().is_empty(),
        "…nor leave workspace state behind: {:?}",
        ws.workspace_ids()
    );

    // A build carries its context, and nothing here says where that
    // context's workspace begins. Refused before any ssh.
    let build = ws
        .ulak(&server)
        .env("ULAK_HOST", &server.alias)
        .args(["docker", "build", "-t", "ulak-e2e-no-workspace", "."])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&build.stderr);
    assert!(
        !build.status.success() && said.contains("no Ulak workspace") && said.contains("ulak init"),
        "a build with no workspace must be refused with the way to make one, got {:?}\n{said}",
        build.status.code()
    );

    // Nor does a command that changes the server go to one no workspace
    // chose: the same `ULAK_HOST` that answers `version` must not remove.
    let remove = ws
        .ulak(&server)
        .env("ULAK_HOST", &server.alias)
        .args(["docker", "rm", "-f", "ulak-e2e-no-workspace-absent"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&remove.stderr);
    assert!(
        !remove.status.success() && said.contains("no Ulak workspace"),
        "`docker rm` with no workspace must be refused before any ssh, got {:?}\n{said}",
        remove.status.code()
    );

    // No server named anywhere: still a refusal, now with both ways out.
    let nowhere = ws
        .ulak(&server)
        .env_remove("ULAK_HOST")
        .args(version)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&nowhere.stderr);
    assert!(
        !nowhere.status.success() && said.contains("ulak init") && said.contains("ULAK_HOST="),
        "with no server named the refusal must offer `ulak init` and ULAK_HOST, got {:?}\n{said}",
        nowhere.status.code()
    );
}

/// Docker's root shorthands and their nested spellings are ONE command —
/// that is what the catalog's `alias_of` records, and the only proof of
/// it that cannot rot is identical output for identical flags.
///
/// The pairs here are the read-only ones, so both spellings can run
/// against the same state; the destructive pair gets its own test below
/// because the first removal leaves the second nothing to do.
#[test]
fn a_root_shorthand_and_its_nested_spelling_are_one_command() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "aliases");
    let talker = probe.talker();
    let by_label = probe.by_label();

    let listing = same_command(
        &ws,
        &server,
        &["ps"],
        &["container", "ls"],
        &["-a", "--filter", &by_label, "--format", "{{.Names}}"],
    );
    assert!(
        listing.lines().any(|l| l == talker),
        "both spellings must list {talker:?}, got:\n{listing}"
    );

    let images = same_command(
        &ws,
        &server,
        &["images"],
        &["image", "ls"],
        &["--format", "{{.Repository}}:{{.Tag}}", "alpine"],
    );
    assert!(
        images.lines().any(|l| l == "alpine:3.20"),
        "both spellings must list alpine:3.20, got:\n{images}"
    );

    let history = same_command(
        &ws,
        &server,
        &["history"],
        &["image", "history"],
        &["--format", "{{.CreatedBy}}", "alpine:3.20"],
    );
    assert!(
        !history.trim().is_empty(),
        "both spellings must return alpine's build history, got nothing"
    );

    let version = same_command(
        &ws,
        &server,
        &["info"],
        &["system", "info"],
        &["--format", "{{.ServerVersion}}"],
    );
    assert_eq!(
        version.trim(),
        server_says(&server, "docker info --format '{{.ServerVersion}}'"),
        "both spellings of info must report the remote daemon's version"
    );

    ws.forget_on_server(&server);
}

#[test]
fn an_unprinted_long_form_resolves_to_the_same_command() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "unprinted");
    let talker = probe.talker();
    let volume = probe.volume();
    let by_label = probe.by_label();

    let volumes = same_command(
        &ws,
        &server,
        &["volume", "list"],
        &["volume", "ls"],
        &["-q", "--filter", &by_label],
    );
    assert_eq!(
        volumes.trim(),
        volume,
        "both spellings must list exactly {volume:?}, got:\n{volumes}"
    );

    let listing = same_command(
        &ws,
        &server,
        &["container", "ps"],
        &["container", "ls"],
        &["-a", "--filter", &by_label, "--format", "{{.Names}}"],
    );
    assert!(
        listing.lines().any(|l| l == talker),
        "both spellings must list {talker:?}, got:\n{listing}"
    );

    ws.forget_on_server(&server);
}

#[test]
fn both_spellings_of_image_removal_actually_remove() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "removal");
    let alias_a = probe.tag("alias-a");
    let alias_b = probe.tag("alias-b");

    for tag in [&alias_a, &alias_b] {
        ws.ulak(&server)
            .args(["docker", "tag", "alpine:3.20", tag])
            .assert()
            .success();
        assert!(
            server
                .ssh(&format!("docker image inspect {tag} >/dev/null"))
                .status
                .success(),
            "`ulak docker tag` did not create {tag} on the remote daemon"
        );
    }

    ws.ulak(&server)
        .args(["docker", "rmi", &alias_a])
        .assert()
        .success();
    ws.ulak(&server)
        .args(["docker", "image", "rm", &alias_b])
        .assert()
        .success();

    for tag in [&alias_a, &alias_b] {
        assert!(
            !server
                .ssh(&format!("docker image inspect {tag} >/dev/null 2>&1"))
                .status
                .success(),
            "{tag} survived its removal — both spellings must really remove"
        );
    }

    ws.forget_on_server(&server);
}

#[test]
fn logs_and_exec_stream_back_without_a_terminal() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "streams");
    let talker = probe.talker();

    // `docker run -d` returns before the container has said anything, so poll for the marker.
    let deadline = Instant::now() + Duration::from_secs(30);
    let logs = loop {
        let text = docker_stdout(&ws, &server, &["logs", &talker]);
        if text.contains(LOG_MARKER) {
            break text;
        }
        assert!(
            Instant::now() < deadline,
            "`ulak docker logs {talker}` never carried {LOG_MARKER:?} home; last output:\n{text}"
        );
        std::thread::sleep(Duration::from_millis(250));
    };
    assert!(
        !logs.contains('\r'),
        "`ulak docker logs` output must be LF-only over a pipe, got:\n{logs:?}"
    );

    // `-t` here is Docker's `--timestamps`, not a TTY request.
    let stamped = docker_stdout(&ws, &server, &["logs", "-t", &talker]);
    assert!(
        stamped.contains(LOG_MARKER),
        "`ulak docker logs -t` must still carry the output, got:\n{stamped}"
    );
    assert!(
        !stamped.contains('\r'),
        "`ulak docker logs -t` must not allocate a pty — CR found in:\n{stamped:?}"
    );

    // A real file, not a pipe: the TTY decision reads `stdout().is_terminal()`.
    let redirected = ws.home.join("../logs-t.log");
    let sink = std::fs::File::create(&redirected).expect("create the redirect target");
    let status = ws
        .ulak_raw(&server)
        .args(["docker", "logs", "-t", &talker])
        .stdout(std::process::Stdio::from(sink))
        .status()
        .expect("spawn ulak docker logs");
    assert!(status.success(), "a redirected `logs -t` must succeed");
    let written = std::fs::read(&redirected).expect("read the redirect target");
    assert!(
        !written.contains(&b'\r'),
        "`ulak docker logs -t > file` must write LF-only, got:\n{:?}",
        String::from_utf8_lossy(&written)
    );
    assert!(
        String::from_utf8_lossy(&written).contains(LOG_MARKER),
        "the redirected file must hold the container's output, got:\n{:?}",
        String::from_utf8_lossy(&written)
    );

    let said = docker_stdout(&ws, &server, &["exec", &talker, "echo", "hi"]);
    assert_eq!(
        said, "hi\n",
        "`ulak docker exec {talker} echo hi` must print exactly \"hi\\n\", got {said:?}"
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_piped_stdin_arrives_byte_for_byte() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "stdin");
    let talker = probe.talker();

    let out = ws
        .ulak(&server)
        .args(["docker", "exec", "-i", &talker, "cat"])
        .write_stdin(BINARY_PAYLOAD.to_vec())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "`ulak docker exec -i {talker} cat` failed with {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.stdout, BINARY_PAYLOAD,
        "piped stdin must arrive byte-for-byte\n  expected: {BINARY_PAYLOAD:?}\n  got:      {:?}",
        out.stdout
    );

    ws.forget_on_server(&server);
}

// Neither 0 nor 1, so the code can only have come from the far side.
#[test]
fn an_exec_exit_code_arrives_verbatim() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "exitcode");
    let talker = probe.talker();

    let out = ws
        .ulak(&server)
        .args(["docker", "exec", &talker, "sh", "-c", "exit 7"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(7),
        "`ulak docker exec … 'exit 7'` must exit 7, got {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );

    let out = ws
        .ulak(&server)
        .args(["docker", "exec", &talker, "true"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "`ulak docker exec … true` must exit 0, got {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );

    ws.forget_on_server(&server);
}

#[test]
fn a_docker_global_rides_along_on_every_route_but_compose() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "globals");
    let talker = probe.talker();
    let by_label = probe.by_label();
    let tail = ["-a", "--filter", &by_label, "--format", "{{.Names}}"];

    let plain = docker_stdout(&ws, &server, &[&["ps"][..], &tail[..]].concat());
    let with_global = docker_stdout(
        &ws,
        &server,
        &[&["--log-level", "debug", "ps"][..], &tail[..]].concat(),
    );
    assert!(
        with_global.lines().any(|l| l == talker),
        "`ulak docker --log-level debug ps` must still list {talker:?}, got:\n{with_global}"
    );
    // Docker's debug chatter goes to stderr, so stdout must match the run without the flag.
    assert_eq!(
        with_global, plain,
        "a Docker global must not change what `ps` reports on stdout\n  without: \
         {plain:?}\n  with:    {with_global:?}"
    );

    ws.forget_on_server(&server);
}

// Scoped by label; the running container shares it and must survive.
#[test]
fn container_prune_names_the_container_it_removed() {
    let Some(server) = TestServer::shared() else {
        return;
    };
    let ws = wired(&server);
    let mut probe = Probe::new(&server, "prune");
    let talker = probe.talker();
    let (goner, id) = probe.stopped();
    let by_label = probe.by_label();

    let pruned = docker_stdout(
        &ws,
        &server,
        &["container", "prune", "-f", "--filter", &by_label],
    );
    assert!(
        pruned.contains("Total reclaimed space"),
        "`ulak docker container prune` must report what it reclaimed, got:\n{pruned}"
    );
    assert!(
        pruned.contains(&id),
        "the prune must name the container it removed ({id}), got:\n{pruned}"
    );
    assert!(
        !server
            .ssh(&format!("docker container inspect {id} >/dev/null 2>&1"))
            .status
            .success(),
        "{goner} survived a prune that claimed to have removed it"
    );
    assert!(
        server
            .ssh(&format!("docker container inspect {talker} >/dev/null"))
            .status
            .success(),
        "the prune took the RUNNING {talker} with it — the label filter did not hold"
    );

    ws.forget_on_server(&server);
}

fn docker_stdout(ws: &Workspace, server: &TestServer, args: &[&str]) -> String {
    let out = ws.ulak(server).arg("docker").args(args).output().unwrap();
    assert!(
        out.status.success(),
        "`ulak docker {}` failed with {:?}\nstdout: {}\nstderr: {}",
        args.join(" "),
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

// Docker 29's `system df` races a parallel scenario's container removal with `rw layer
// snapshot not found`; retry only that error.
fn docker_stdout_after_storage_settles(
    ws: &Workspace,
    server: &TestServer,
    args: &[&str],
) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let out = ws.ulak(server).arg("docker").args(args).output().unwrap();
        if out.status.success() {
            return String::from_utf8_lossy(&out.stdout).into_owned();
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !stderr.contains("rw layer snapshot not found") || Instant::now() >= deadline {
            panic!(
                "`ulak docker {}` failed with {:?}\nstdout: {}\nstderr: {}",
                args.join(" "),
                out.status.code(),
                String::from_utf8_lossy(&out.stdout),
                stderr
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// Agreement alone would be satisfied by two empty tables.
fn same_command(
    ws: &Workspace,
    server: &TestServer,
    short: &[&str],
    nested: &[&str],
    tail: &[&str],
) -> String {
    let short_name = short.join(" ");
    let nested_name = nested.join(" ");
    let from_short = docker_stdout(ws, server, &[short, tail].concat());
    let from_nested = docker_stdout(ws, server, &[nested, tail].concat());
    assert_eq!(
        from_short, from_nested,
        "`docker {short_name}` is an alias of `docker {nested_name}` in the catalog, so \
         identical flags must give identical output\n  {short_name}: {from_short:?}\n  \
         {nested_name}: {from_nested:?}"
    );
    from_short
}

fn server_says(server: &TestServer, remote_cmd: &str) -> String {
    let out = server.ssh(remote_cmd);
    let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(
        out.status.success() && !said.is_empty(),
        "the harness could not read `{remote_cmd}` from the server: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    said
}
