//! E2e harness. `ULAK_TEST_E2E`: docker (default fixture), host:<name> (real server), skip.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use tempfile::TempDir;

const IMAGE: &str = "ulak-e2e-sshd:latest";

// Tests that replace compose.yaml and keep testing the tree must restore this.
pub const TREE_COMPOSE: &str =
    "services:\n  web:\n    image: nginx:alpine\n    volumes:\n      - .:/app:ro\n";

pub struct TestServer {
    pub alias: String,
    pub env: Vec<(String, String)>,
    kind: Kind,
    link: Link,
    seeded: Mutex<Vec<(String, String)>>,
}

enum Kind {
    Docker { container_id: String },
    Real,
}

// ulak runs behind an `ssh` shim that adds `-F <active>`; the harness's own ssh bypasses it
// so a test can still see the server while the link is cut.
struct Link {
    _state: TempDir,
    active: PathBuf,
    good_path: PathBuf,
    good: Mutex<String>,
    broken: String,
    real_ssh: String,
    runtime: PathBuf,
    stall: PathBuf,
    pull_began: PathBuf,
    stall_push: PathBuf,
    push_began: PathBuf,
}

impl Link {
    fn apply(&self, text: &str) {
        std::fs::write(&self.active, text).expect("write ssh config");
    }

    fn heal(&self) {
        self.apply(&self.healthy());
    }

    fn healthy(&self) -> String {
        self.good
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .to_string()
    }

    fn rewrite_good(&self, text: String) {
        std::fs::write(&self.good_path, &text).expect("write good ssh config");
        *self.good.lock().unwrap_or_else(|e| e.into_inner()) = text;
        self.heal();
    }

    // An established master survives a config change, so cutting the link must kill it too.
    fn drop_masters(&self) {
        let _ = Command::new("pkill")
            .arg("-f")
            .arg(self.runtime.display().to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = std::fs::remove_dir_all(self.runtime.join("ulak"));
    }
}

impl TestServer {
    pub fn start() -> Option<TestServer> {
        sweep_leaked_services();
        match std::env::var("ULAK_TEST_E2E").as_deref() {
            Ok("skip") => {
                eprintln!("e2e: skipped (ULAK_TEST_E2E=skip)");
                None
            }
            Ok(host) if host.starts_with("host:") => Some(Self::attach_real(
                host.trim_start_matches("host:").to_string(),
            )),
            _ => Self::start_docker(),
        }
    }

    pub fn is_real_host(&self) -> bool {
        matches!(self.kind, Kind::Real)
    }

    // Tests in a binary run in parallel on this one server: name every resource for its
    // scenario, and scope or poll any "the server holds nothing" assertion.
    pub fn shared() -> Option<Arc<TestServer>> {
        static LIVE: Mutex<Weak<TestServer>> = Mutex::new(Weak::new());
        // Held across the boot so concurrent tests do not each boot a server.
        let mut slot = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(server) = slot.upgrade() {
            return Some(server);
        }
        let Some(server) = TestServer::start() else {
            assert_eq!(
                std::env::var("ULAK_TEST_E2E").as_deref(),
                Ok("skip"),
                "no e2e backend came up, and these tests must not report ok for that. \
                 Start docker, or point the suite at a server with ULAK_TEST_E2E=host:<name>, \
                 or say ULAK_TEST_E2E=skip and mean it"
            );
            return None;
        };
        let server = Arc::new(server);
        *slot = Arc::downgrade(&server);
        Some(server)
    }

    // ssh keeps the first value it obtains for a keyword, so the override precedes the Include.
    fn attach_real(alias: String) -> TestServer {
        let state = TempDir::new().expect("tempdir");
        let user_config = std::env::var("HOME")
            .map(|h| format!("{h}/.ssh/config"))
            .unwrap_or_default();
        let good = format!("Include {user_config}\n");
        let broken = format!(
            "Host {alias}\n\x20 HostName 192.0.2.1\n\x20 ConnectTimeout 5\nInclude {user_config}\n"
        );
        let server = TestServer {
            alias,
            env: Vec::new(),
            kind: Kind::Real,
            link: Self::wire(state, good, broken),
            seeded: Mutex::new(Vec::new()),
        };
        server.finish_wiring()
    }

    fn wire(state: TempDir, good: String, broken: String) -> Link {
        let active = state.path().join("ssh_config");
        let good_path = state.path().join("ssh_config.good");
        let stall = state.path().join("stall-the-pull");
        let pull_began = state.path().join("pull-began");
        let stall_push = state.path().join("stall-the-push");
        let push_began = state.path().join("push-began");
        let link = Link {
            active,
            good_path,
            good: Mutex::new(String::new()),
            broken,
            real_ssh: which_ssh(),
            runtime: short_runtime_dir(),
            stall,
            pull_began,
            stall_push,
            push_began,
            _state: state,
        };
        link.rewrite_good(good);
        link
    }

    fn finish_wiring(mut self) -> TestServer {
        let bin = self.link._state.path().join("bin");
        std::fs::create_dir_all(&bin).expect("mkdir shim bin");
        let shim = bin.join("ssh");
        std::fs::write(
            &shim,
            // The pull's command carries both `--sender` and `--server`, so match it first.
            format!(
                "#!/bin/sh\n\
                 case \"$*\" in\n\
                 \x20 *--sender*)\n\
                 \x20   if [ -f {stall} ]; then\n\
                 \x20     : > {began}\n\
                 \x20     sleep \"$(cat {stall})\"\n\
                 \x20   fi\n\
                 \x20   ;;\n\
                 \x20 *\"rsync --server\"*)\n\
                 \x20   if [ -f {stall_push} ]; then\n\
                 \x20     : > {push_began}\n\
                 \x20     sleep \"$(cat {stall_push})\"\n\
                 \x20   fi\n\
                 \x20   ;;\n\
                 esac\n\
                 exec {real} -F {cfg} \"$@\"\n",
                stall = self.link.stall.display(),
                began = self.link.pull_began.display(),
                stall_push = self.link.stall_push.display(),
                push_began = self.link.push_began.display(),
                real = self.link.real_ssh,
                cfg = self.link.active.display()
            ),
        )
        .expect("write ssh shim");
        make_executable(&shim);

        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        self.env = vec![
            ("PATH".into(), path),
            (
                "XDG_RUNTIME_DIR".into(),
                self.link.runtime.display().to_string(),
            ),
        ];
        self
    }

    pub fn break_link(&self) {
        self.link.apply(&self.link.broken);
        self.link.drop_masters();
    }

    pub fn heal_link(&self) {
        self.link.heal();
    }

    pub fn stall_the_pull(&self, secs: u64) {
        let _ = std::fs::remove_file(&self.link.pull_began);
        std::fs::write(&self.link.stall, format!("{secs}\n")).expect("arm the pull stall");
    }

    pub fn stop_stalling_the_pull(&self) {
        let _ = std::fs::remove_file(&self.link.stall);
        let _ = std::fs::remove_file(&self.link.pull_began);
    }

    pub fn wait_until_the_pull_starts(&self, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while !self.link.pull_began.exists() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    // A stall arms the server's shim for every leg in that direction, so every test in a
    // binary that stalls holds this for its whole scenario.
    pub fn exclusive_sync() -> std::sync::MutexGuard<'static, ()> {
        static SOLO: Mutex<()> = Mutex::new(());
        SOLO.lock().unwrap_or_else(|e| e.into_inner())
    }

    // rsync spawns its remote shell before building the file list, so a write made while the
    // push is held lands after ulak's walk and before rsync's scan.
    pub fn stall_the_push(&self, secs: u64) {
        let _ = std::fs::remove_file(&self.link.push_began);
        std::fs::write(&self.link.stall_push, format!("{secs}\n")).expect("arm the push stall");
    }

    pub fn stop_stalling_the_push(&self) {
        let _ = std::fs::remove_file(&self.link.stall_push);
        let _ = std::fs::remove_file(&self.link.push_began);
    }

    pub fn wait_until_the_push_starts(&self, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while !self.link.push_began.exists() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    pub fn refuse_keys(&self) {
        let refused = format!(
            "Host {alias}\n\x20 PubkeyAuthentication no\n\x20 PasswordAuthentication no\n\
             \x20 KbdInteractiveAuthentication no\n\x20 GSSAPIAuthentication no\n{good}",
            alias = self.alias,
            good = self.link.healthy(),
        );
        self.link.apply(&refused);
        self.link.drop_masters();
    }

    fn start_docker() -> Option<TestServer> {
        // A missing daemon must fail, not skip: libtest hides stderr of passing tests.
        // Skipping must be asked for with `ULAK_TEST_E2E=skip`.
        assert!(
            status_ok(Command::new("docker").args(["info"])),
            "e2e needs a Docker daemon and none answered `docker info`.\n\
             Start one (OrbStack or Docker Desktop), or point the suite at a real \
             server with ULAK_TEST_E2E=host:<name>.\n\
             To run without it — and know that every e2e assertion below is being \
             skipped — set ULAK_TEST_E2E=skip."
        );

        let fixture_dir = repo_root().join("e2e/sshd");
        let build = Command::new("docker")
            .args(["build", "-t", IMAGE])
            .arg(&fixture_dir)
            .output()
            .expect("docker build spawn");
        assert!(
            build.status.success(),
            "fixture image build failed:\n{}",
            String::from_utf8_lossy(&build.stderr)
        );

        let run = Command::new("docker")
            .args([
                "run",
                "-d",
                "--privileged",
                "-e",
                "DOCKER_TLS_CERTDIR=",
                "-p",
                "127.0.0.1:0:22",
            ])
            .args(no_registry_hosts())
            .arg(IMAGE)
            .output()
            .expect("docker run spawn");
        assert!(
            run.status.success(),
            "fixture container start failed:\n{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let container_id = String::from_utf8_lossy(&run.stdout).trim().to_string();

        let server = Self::configure_docker(container_id, fixture_dir);
        Some(server)
    }

    fn configure_docker(container_id: String, _fixture_dir: PathBuf) -> TestServer {
        let state = TempDir::new().expect("tempdir");
        let port = mapped_ssh_port(&container_id);

        let key = state.path().join("id_ed25519");
        let keygen = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&key)
            .output()
            .expect("ssh-keygen spawn");
        assert!(keygen.status.success(), "ssh-keygen failed");
        let pubkey = std::fs::read(key.with_extension("pub")).expect("read pubkey");

        let mut exec = Command::new("docker")
            .args([
                "exec",
                "-i",
                &container_id,
                "sh",
                "-c",
                // The entrypoint also creates ~/.ssh; doing it here avoids racing its boot.
                "mkdir -p /home/dev/.ssh \
                 && cat > /home/dev/.ssh/authorized_keys \
                 && chown -R dev:dev /home/dev/.ssh \
                 && chmod 700 /home/dev/.ssh \
                 && chmod 600 /home/dev/.ssh/authorized_keys",
            ])
            .stdin(Stdio::piped())
            .spawn()
            .expect("docker exec spawn");
        use std::io::Write;
        exec.stdin.take().unwrap().write_all(&pubkey).unwrap();
        assert!(
            exec.wait().unwrap().success(),
            "authorized_keys install failed"
        );

        let alias = "ulak-e2e";
        let server = TestServer {
            alias: alias.to_string(),
            env: Vec::new(),
            kind: Kind::Docker { container_id },
            link: {
                let good = fixture_config(state.path(), alias, port);
                Self::wire(state, good, blackhole_config(alias))
            },
            seeded: Mutex::new(Vec::new()),
        }
        .finish_wiring();

        server.wait_until_ready();
        server
    }

    fn wait_until_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if self.try_ssh("true") {
                break;
            }
            assert!(Instant::now() < deadline, "fixture sshd never became ready");
            std::thread::sleep(Duration::from_millis(500));
        }
        loop {
            if self.try_ssh("docker info >/dev/null 2>&1") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "fixture dockerd never became ready"
            );
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn try_ssh(&self, remote_cmd: &str) -> bool {
        self.ssh_raw(remote_cmd)
            .map(|out| out.status.success())
            .unwrap_or(false)
    }

    pub fn ssh(&self, remote_cmd: &str) -> Output {
        self.ssh_raw(remote_cmd).expect("ssh spawn")
    }

    // For teardown, which may run in `Drop` during an unwind where a second panic aborts.
    pub fn ssh_quiet(&self, remote_cmd: &str) -> Option<Output> {
        self.ssh_raw(remote_cmd).ok()
    }

    // Every scenario that runs a container calls this; tests never pull images. The image is
    // handed over from this machine's daemon once per server, under the lock.
    pub fn needs_image(&self, image: &str) {
        let mut seeded = self.seeded.lock().unwrap_or_else(|e| e.into_inner());
        let said = match seeded.iter().find(|(name, _)| name == image) {
            Some((_, said)) => said.clone(),
            None => {
                let said = self.seed(image).err().unwrap_or_default();
                seeded.push((image.to_string(), said.clone()));
                said
            }
        };
        assert!(
            said.is_empty(),
            "the e2e server needs the image {image}, and {said}.\n\
             \n\
             This suite never pulls: Docker Hub counts its anonymous limit per IP, \
             so a suite that pulls goes red on the fourth run of a day for reasons \
             that have nothing to do with ulak. It seeds the server from your own \
             daemon instead.\n\
             \n\
             Fix it once, here, with:  docker pull {image}"
        );
    }

    fn seed(&self, image: &str) -> Result<(), String> {
        if self
            .ssh(&format!("docker image inspect {image} >/dev/null 2>&1"))
            .status
            .success()
        {
            return Ok(());
        }
        if !status_ok(Command::new("docker").args(["image", "inspect", image])) {
            return Err("this machine's own daemon has no copy to hand over".to_string());
        }
        self.hand_over(image)
            .map_err(|e| format!("handing it over from this machine failed: {e}"))
    }

    fn hand_over(&self, image: &str) -> Result<(), String> {
        let mut save = Command::new("docker")
            .args(["save", image])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot run docker save: {e}"))?;
        let feed = save
            .stdout
            .take()
            .ok_or_else(|| "docker save produced no stdout".to_string())?;
        let load = Command::new(&self.link.real_ssh)
            .arg("-F")
            .arg(&self.link.good_path)
            .args(["-o", "ConnectTimeout=5", "-o", "BatchMode=yes"])
            .arg(&self.alias)
            .arg("docker load")
            .stdin(Stdio::from(feed))
            .output()
            .map_err(|e| format!("cannot run docker load over ssh: {e}"))?;
        let saved = save.wait().map_err(|e| e.to_string())?;
        if !saved.success() {
            return Err(format!("`docker save {image}` failed on this machine"));
        }
        if !load.status.success() {
            return Err(String::from_utf8_lossy(&load.stderr).trim().to_string());
        }
        Ok(())
    }

    // Bypasses the shim with the healthy config, so tests can see the server while ulak cannot.
    fn ssh_raw(&self, remote_cmd: &str) -> std::io::Result<Output> {
        Command::new(&self.link.real_ssh)
            .arg("-F")
            .arg(&self.link.good_path)
            .args(["-o", "ConnectTimeout=5", "-o", "BatchMode=yes"])
            .arg(&self.alias)
            .arg(remote_cmd)
            .output()
    }

    pub fn env_for(&self, cmd: &mut Command) {
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
    }

    // Docker backend only; `break_link()` is the portable way to lose a connection.
    pub fn restart(&self) -> bool {
        let Kind::Docker { container_id } = &self.kind else {
            return false;
        };
        let ok = Command::new("docker")
            .args(["restart", container_id])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            // The published port changes on every restart; the ssh config must follow it.
            let port = mapped_ssh_port(container_id);
            self.link
                .rewrite_good(fixture_config(self.link._state.path(), &self.alias, port));
            self.wait_until_ready();
        }
        ok
    }

    pub fn as_root(&self, script: &str) -> Option<Output> {
        let Kind::Docker { container_id } = &self.kind else {
            return None;
        };
        Some(
            Command::new("docker")
                .args(["exec", container_id, "sh", "-c", script])
                .output()
                .expect("docker exec spawn"),
        )
    }
}

// SIGKILLed test binaries leave TTL-free services probing forever. Matching this binary's
// own path keeps the user's installed `ulak` service untouched.
fn sweep_leaked_services() {
    let exe = env!("CARGO_BIN_EXE_ulak");
    let _ = Command::new("pkill")
        .arg("-f")
        .arg(format!("{exe} service run"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

// `ULAK_TEST_E2E_HUB=block` audits that no scenario reaches Docker Hub; fixture only.
// `--add-host` because docker rewrites /etc/hosts on every container start.
fn no_registry_hosts() -> Vec<String> {
    if std::env::var("ULAK_TEST_E2E_HUB").as_deref() != Ok("block") {
        return Vec::new();
    }
    [
        "registry-1.docker.io",
        "index.docker.io",
        "registry.docker.io",
        "auth.docker.io",
        "production.cloudflare.docker.com",
    ]
    .iter()
    .flat_map(|host| ["--add-host".to_string(), format!("{host}:127.0.0.1")])
    .collect()
}

fn fixture_config(state: &Path, alias: &str, port: u16) -> String {
    format!(
        "Host {alias}\n\
         \x20 HostName 127.0.0.1\n\
         \x20 Port {port}\n\
         \x20 User dev\n\
         \x20 IdentityFile {key}\n\
         \x20 IdentitiesOnly yes\n\
         \x20 StrictHostKeyChecking accept-new\n\
         \x20 UserKnownHostsFile {known_hosts}\n",
        key = state.join("id_ed25519").display(),
        known_hosts = state.join("known_hosts").display(),
    )
}

// Short: control socket paths must stay under the ~104-byte unix limit. Per-test, so
// cutting the link takes only this test's masters.
fn short_runtime_dir() -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = PathBuf::from(format!(
        "/tmp/ulak-e2e-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("runtime dir");
    dir
}

// RFC 5737 TEST-NET-1 is unroutable: connects hang like lost wifi instead of failing fast.
fn blackhole_config(alias: &str) -> String {
    format!("Host {alias}\n\x20 HostName 192.0.2.1\n\x20 Port 22\n\x20 ConnectTimeout 5\n")
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.link.drop_masters();
        let _ = std::fs::remove_dir_all(&self.link.runtime);
        if let Kind::Docker { container_id, .. } = &self.kind {
            // `-v`: the fixture image declares `VOLUME /var/lib/docker`, which leaks on every boot.
            let _ = Command::new("docker")
                .args(["rm", "-f", "-v", container_id])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("repo root")
        .to_path_buf()
}

pub struct Workspace {
    _tmp: TempDir,
    pub home: PathBuf,
    pub project: PathBuf,
}

impl Workspace {
    pub fn new() -> Workspace {
        let tmp = TempDir::new().expect("workspace tempdir");
        let home = tmp.path().join("home");
        let project = tmp.path().join("proj");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("compose.yaml"), TREE_COMPOSE).unwrap();
        Workspace {
            _tmp: tmp,
            home,
            project,
        }
    }

    pub fn set_host(&self, alias: &str) {
        std::fs::write(
            self.project.join("ulak.local.toml"),
            format!("host = \"{alias}\"\n"),
        )
        .unwrap();
    }

    pub fn use_demo_fixture(&self) {
        let src = repo_root().join("examples/demo");
        copy_tree(&src, &self.project);
        let _ = std::fs::remove_dir_all(self.project.join("data"));
    }

    pub fn ulak_raw(&self, server: &TestServer) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ulak"));
        cmd.current_dir(&self.project);
        self.sandbox_env(&mut cmd);
        for (k, v) in &server.env {
            cmd.env(k, v);
        }
        cmd
    }

    fn sandbox_env<C: EnvSink>(&self, cmd: &mut C) {
        cmd.set_env("HOME", self.home.as_os_str());
        cmd.set_env("XDG_STATE_HOME", self.home.join(".local/state").as_os_str());
        cmd.unset_env("XDG_CONFIG_HOME");
    }

    pub fn ulak_alone(&self) -> assert_cmd::Command {
        let mut cmd = assert_cmd::Command::cargo_bin("ulak").expect("ulak binary");
        cmd.current_dir(&self.project);
        self.sandbox_env(&mut cmd);
        cmd
    }

    pub fn ulak(&self, server: &TestServer) -> assert_cmd::Command {
        let mut cmd = assert_cmd::Command::cargo_bin("ulak").expect("ulak binary");
        cmd.current_dir(&self.project);
        self.sandbox_env(&mut cmd);
        for (k, v) in &server.env {
            cmd.env(k, v);
        }
        cmd
    }

    pub fn workspaces_dir(&self) -> PathBuf {
        self.home.join(".local/state/ulak/workspaces")
    }

    pub fn stacks_dir(&self) -> PathBuf {
        self.home.join(".local/state/ulak/stacks")
    }

    // A workspace id follows the first `-f`, so several compose files make several workspaces.
    pub fn forget_on_server(&self, server: &TestServer) {
        for id in self.workspace_ids() {
            // Never `ssh`, which panics: this runs from `Drop` during unwinds, where a second panic
            // aborts the binary.
            let root = self.remote_workspace_root(&id);
            let _ = server.ssh_quiet(&format!("rm -rf {root}"));
        }
        if let Some(namespace) = self.workspace_namespace() {
            let _ = server.ssh_quiet(&format!("rmdir .ulak/workspaces/{namespace}"));
        }
    }

    pub fn workspace_ids(&self) -> Vec<String> {
        std::fs::read_dir(self.workspaces_dir())
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| e.path().is_dir())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn workspace_namespace(&self) -> Option<String> {
        std::fs::read_to_string(self.home.join(".local/state/ulak/client/namespace")).ok()
    }

    pub fn remote_workspace_root(&self, id: &str) -> String {
        let namespace = self
            .workspace_namespace()
            .expect("a workspace id must have a client namespace");
        format!(".ulak/workspaces/{namespace}/{id}")
    }

    pub fn write(&self, rel: &str, contents: &str) {
        let p = self.project.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, contents).unwrap();
    }

    /// How many records the SERVICE's audit trail gained between two
    /// wall-clock instants, by each record's own `ts_ms`.
    ///
    /// By timestamp and not as a difference of line counts: the product
    /// rotates a trail that has grown past its cap (`audit::CAP`) to
    /// `commands.jsonl.1`, and a rotation inside the window would turn a
    /// difference of lengths into nonsense. Both files are read for the
    /// same reason.
    pub fn service_records_between(&self, from_ms: u64, to_ms: u64) -> usize {
        let dir = self.home.join(".local/state/ulak/service");
        ["commands.jsonl.1", "commands.jsonl"]
            .iter()
            .filter_map(|name| std::fs::read_to_string(dir.join(name)).ok())
            .flat_map(|text| {
                text.lines()
                    .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
                    .filter_map(|entry| entry["ts_ms"].as_u64())
                    .collect::<Vec<_>>()
            })
            .filter(|at| (from_ms..=to_ms).contains(at))
            .count()
    }

    /// Every rsync the SERVICE ran, in order, as "direction + whether the
    /// name was held back" — read from the audit trail the product keeps
    /// anyway, so a diagnosis needs no test seam in the product.
    ///
    /// A path that will not leave the server is always one of two
    /// stories, and only the ORDER of the legs tells them apart: a push
    /// that recreates it, or a pull that carries it home. `dn`/`up` plus
    /// the hold rule that was (or was not) in force answers both.
    pub fn rsync_trail(&self, needle: &str) -> String {
        let trail = self.home.join(".local/state/ulak/service/commands.jsonl");
        let Ok(text) = std::fs::read_to_string(&trail) else {
            return format!("(no audit trail at {})", trail.display());
        };
        let mut lines = Vec::new();
        for entry in text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        {
            if entry["kind"] != "rsync" {
                continue;
            }
            let argv: Vec<String> = entry["argv"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let dir = match argv.last() {
                Some(dst) if dst.contains(':') => "up",
                Some(_) => "dn",
                None => "??",
            };
            let held: Vec<&String> = argv
                .iter()
                .filter(|a| a.starts_with("--filter=- ") && a.contains(needle))
                .collect();
            let dest = argv.last().cloned().unwrap_or_default();
            lines.push(format!(
                "  {} {} exit={} dest={dest} held={:?}",
                entry["ts_unix"], dir, entry["exit"], held
            ));
        }
        lines.join("\n")
    }
}

pub fn desired(ws: &Workspace) -> Option<serde_json::Value> {
    stack_file(ws, "desired.json")
}

pub fn desired_for(ws: &Workspace, identity: &str) -> Option<serde_json::Value> {
    stack_file_for(ws, "desired.json", identity)
}

pub fn service_status(ws: &Workspace) -> Option<serde_json::Value> {
    stack_file(ws, "status.json")
}

pub fn service_status_for(ws: &Workspace, identity: &str) -> Option<serde_json::Value> {
    stack_dir_for(ws, identity)
        .and_then(|dir| std::fs::read_to_string(dir.join("status.json")).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
}

fn stack_file(ws: &Workspace, name: &str) -> Option<serde_json::Value> {
    stack_files(ws, name).into_iter().next()
}

fn stack_file_for(ws: &Workspace, name: &str, identity: &str) -> Option<serde_json::Value> {
    let dir = stack_dir_for(ws, identity)?;
    std::fs::read_to_string(dir.join(name))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

fn stack_dir_for(ws: &Workspace, identity: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(ws.stacks_dir()).ok()?;
    entries.flatten().map(|entry| entry.path()).find(|dir| {
        std::fs::read_to_string(dir.join("desired.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .is_some_and(|desired| desired["identity"] == identity)
    })
}

fn stack_files(ws: &Workspace, name: &str) -> Vec<serde_json::Value> {
    let Ok(entries) = std::fs::read_dir(ws.stacks_dir()) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path().join(name))
        .filter(|p| p.is_file())
        .collect();
    paths.sort();
    paths
        .into_iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .filter_map(|text| serde_json::from_str(&text).ok())
        .collect()
}

pub struct Service {
    child: std::process::Child,
    log: PathBuf,
    stacks: PathBuf,
}

impl Service {
    pub fn start(ws: &Workspace, server: &TestServer) -> Service {
        let log = ws.home.join("../service.log");
        let sink = std::fs::File::create(&log).expect("service log");
        let child = ws
            .ulak_raw(server)
            .args(["service", "run", "--foreground"])
            .stdout(Stdio::null())
            .stderr(Stdio::from(sink))
            .spawn()
            .expect("spawn ulak service");
        Service {
            child,
            log,
            stacks: ws.stacks_dir(),
        }
    }

    pub fn wait_status(
        &self,
        ws: &Workspace,
        secs: u64,
        what: &str,
        want: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Some(st) = service_status(ws)
                && want(&st)
            {
                return st;
            }
            assert!(
                Instant::now() < deadline,
                "the service never reported {what}; last status: {:?}",
                service_status(ws)
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    pub fn wait_status_for(
        &self,
        ws: &Workspace,
        identity: &str,
        secs: u64,
        what: &str,
        want: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Some(st) = service_status_for(ws, identity)
                && want(&st)
            {
                return st;
            }
            assert!(
                Instant::now() < deadline,
                "the service never reported {what} for {identity}; last status: {:?}",
                service_status_for(ws, identity)
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    pub fn said(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// The pids the service has recorded for its tunnel children: the
    /// `tunnels.pid` and `reverse.pid` files its own sweep reads.
    pub fn tunnel_pids(&self) -> Vec<u32> {
        let mut pids = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&self.stacks) {
            for dir in entries.flatten().map(|e| e.path()) {
                for pid_file in [dir.join("tunnels.pid"), dir.join("reverse.pid")] {
                    if let Ok(text) = std::fs::read_to_string(&pid_file) {
                        pids.extend(text.lines().filter_map(|l| l.trim().parse::<u32>().ok()));
                    }
                }
            }
        }
        pids
    }

    /// `kill -<signal> <pid>`, to the service ALONE, then its exit. A
    /// terminal's Ctrl-C signals the whole foreground group and takes the
    /// tunnel children with it; a signal aimed at one pid is what `kill`,
    /// launchd and systemd send, and what a tunnel has to survive nothing
    /// of. Panics if the service has not ended within `secs`.
    pub fn signal_and_wait(&mut self, signal: &str, secs: u64) -> std::process::ExitStatus {
        let sent = Command::new("kill")
            .arg(format!("-{signal}"))
            .arg(self.child.id().to_string())
            .status()
            .expect("kill is needed to signal the service: it ships with every Unix");
        assert!(sent.success(), "kill -{signal} could not reach the service");
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            if let Some(status) = self.child.try_wait().expect("wait for the service") {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "the service was still running {secs}s after SIG{signal}:\n{}",
                self.said()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Is a process with this pid still there? `kill -0` asks without
/// signalling.
pub fn pid_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // A test's SIGKILL spares the tunnel children a terminal's Ctrl-C would take, so reap them
        // from the service's pid files (`tunnels.pid`, `reverse.pid`).
        if let Ok(entries) = std::fs::read_dir(&self.stacks) {
            for dir in entries.flatten().map(|e| e.path()) {
                for pid_file in [dir.join("tunnels.pid"), dir.join("reverse.pid")] {
                    let Ok(text) = std::fs::read_to_string(&pid_file) else {
                        continue;
                    };
                    let _ = std::fs::remove_file(&pid_file);
                    for pid in text.lines().filter_map(|l| l.trim().parse::<u32>().ok()) {
                        let _ = Command::new("kill")
                            .arg(pid.to_string())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                }
            }
        }
        if std::thread::panicking() {
            match std::fs::read_to_string(&self.log) {
                Ok(text) if !text.trim().is_empty() => {
                    eprintln!("--- ulak service said: ---\n{text}\n-----------------------------");
                }
                _ => eprintln!("--- ulak service said nothing at all ---"),
            }
        }
    }
}

// For suites whose steps cannot be split: a break names its link and the ones never run.
pub struct Chain {
    plan: &'static [&'static str],
    at: usize,
}

impl Chain {
    pub fn new(plan: &'static [&'static str]) -> Chain {
        Chain { plan, at: 0 }
    }

    pub fn link<T>(&mut self, body: impl FnOnce() -> T) -> T {
        assert!(
            self.at < self.plan.len(),
            "the chain ran more links than its plan names — add the new scenario to the \
             plan, or the map will point at the wrong one"
        );
        self.at += 1;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)) {
            Ok(value) => value,
            Err(panic) => {
                eprintln!("{}", self.map());
                std::panic::resume_unwind(panic)
            }
        }
    }

    fn map(&self) -> String {
        let broke = self.at - 1;
        let mut out = String::from("\n--- where the chain broke ---\n");
        for (i, name) in self.plan.iter().enumerate() {
            let mark = match i.cmp(&broke) {
                std::cmp::Ordering::Less => "  passed     ",
                std::cmp::Ordering::Equal => "  FAILED     ",
                std::cmp::Ordering::Greater => "  never ran  ",
            };
            out.push_str(mark);
            out.push_str(name);
            out.push('\n');
        }
        out.push_str(
            "\nEverything under the break was abandoned, not passed: these scenarios \
             hand each other one workspace. The panic above is the failure — this is \
             only the map.\n",
        );
        out
    }

    pub fn finish(self) {
        assert_eq!(
            self.at,
            self.plan.len(),
            "the plan names {} links and the test ran {} — the map cannot be trusted \
             until they agree",
            self.plan.len(),
            self.at
        );
    }
}

pub trait EnvSink {
    fn set_env(&mut self, key: &str, value: &std::ffi::OsStr);
    fn unset_env(&mut self, key: &str);
}

impl EnvSink for Command {
    fn set_env(&mut self, key: &str, value: &std::ffi::OsStr) {
        self.env(key, value);
    }
    fn unset_env(&mut self, key: &str) {
        self.env_remove(key);
    }
}

impl EnvSink for assert_cmd::Command {
    fn set_env(&mut self, key: &str, value: &std::ffi::OsStr) {
        self.env(key, value);
    }
    fn unset_env(&mut self, key: &str) {
        self.env_remove(key);
    }
}

pub struct ChildGuard(pub std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn copy_tree(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap().flatten() {
        let target = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

pub fn extract_remote_dir(stderr: &str) -> Option<String> {
    let start = stderr.find("~/.ulak/workspaces/")?;
    let rest = &stderr[start + 2..];
    let end = rest
        .find(|c: char| c.is_whitespace() || c == '\u{1b}')
        .unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

fn mapped_ssh_port(container_id: &str) -> u16 {
    let out = Command::new("docker")
        .args(["port", container_id, "22/tcp"])
        .output()
        .expect("docker port spawn");
    assert!(out.status.success(), "docker port failed");
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .find_map(|l| l.rsplit(':').next()?.trim().parse().ok())
        .expect("parse mapped port")
}

fn which_ssh() -> String {
    let out = Command::new("sh")
        .args(["-c", "command -v ssh"])
        .output()
        .expect("which ssh");
    let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(!p.is_empty(), "no ssh binary on PATH");
    p
}

fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path).expect("stat shim").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).expect("chmod shim");
}

fn status_ok(cmd: &mut Command) -> bool {
    cmd.stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}
