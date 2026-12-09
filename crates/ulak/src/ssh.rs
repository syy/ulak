use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use anyhow::Result;

use crate::proc;
use crate::ui::{self, fail};

// Also the link helper's lifetime (`link.py`): a session through this master has a login this old.
pub(crate) const CONTROL_PERSIST: &str = "600";

// Keepalives and Compression only act on the control master; a mux client's own are ignored.
// ConnectTimeout also bounds a client that falls out of a dead mux and reconnects directly.
const LINK_OPTS: &[&str] = &[
    "ConnectTimeout=10",
    "ServerAliveInterval=15",
    "ServerAliveCountMax=4",
    "TCPKeepAlive=yes",
    "Compression=yes",
];

#[derive(Debug, Clone)]
pub struct Ssh {
    pub dest: String,
    control_dir: PathBuf,
    identity: Vec<String>,
}

impl Ssh {
    pub fn new(dest: &str) -> Result<Ssh> {
        use std::io::IsTerminal;
        let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
        Ssh::new_in(
            dest,
            &std::env::vars().collect(),
            interactive,
            &identity_dir()?,
        )
    }

    pub(crate) fn new_in(
        dest: &str,
        env: &BTreeMap<String, String>,
        interactive: bool,
        identity_dir: &Path,
    ) -> Result<Ssh> {
        Ok(Ssh {
            dest: dest.to_string(),
            control_dir: control_dir()?,
            identity: identity_args(env, interactive, identity_dir)?,
        })
    }

    // Not ssh's %C: with ssh's ~17-char temp suffix it overflows the ~104-byte socket path limit.
    // Re-created on every call: without the directory ssh fails outright instead of going direct.
    pub fn control_path(&self) -> String {
        let _ = crate::invocation::private_dir(&self.control_dir);
        let hash = &crate::hashid::fnv1a128_hex(self.dest.as_bytes())[..16];
        format!("{}/{hash}", self.control_dir.display())
    }

    fn multiplex_args(&self) -> Vec<String> {
        let mut args = vec![
            "-o".into(),
            "ControlMaster=auto".into(),
            "-o".into(),
            format!("ControlPath={}", self.control_path()),
            "-o".into(),
            format!("ControlPersist={CONTROL_PERSIST}"),
        ];
        for k in LINK_OPTS {
            args.push("-o".into());
            args.push((*k).into());
        }
        args.extend(self.identity.iter().cloned());
        args
    }

    pub fn command(&self) -> Command {
        self.command_via(crate::link::program())
    }

    fn command_via(&self, link: Option<PathBuf>) -> Command {
        let mut cmd = match link {
            Some(program) => {
                let mut cmd = Command::new(program);
                cmd.arg(crate::link::SUBCOMMAND);
                cmd
            }
            None => Command::new("ssh"),
        };
        cmd.args(self.multiplex_args());
        cmd
    }

    pub fn run_script(&self, script: &str) -> Result<Output> {
        let first = self.script_attempt(script, true)?;
        if !first.timed_out && first.status.code() != Some(255) {
            return Ok(first.into_output());
        }
        // `-O check` only asks the local socket and says "Master running" for ~72 s after the link
        // died, so a suspect master is retired instead of checked.
        if first.timed_out {
            ui::warn(&format!(
                "{} stopped answering within {}s — dropping the shared connection and retrying directly",
                self.dest,
                proc::SCRIPT.as_secs()
            ));
        }
        self.close_master();
        let second = self.script_attempt(script, false)?;
        if second.timed_out {
            return Err(dead_link(&self.dest, proc::SCRIPT));
        }
        Ok(second.into_output())
    }

    pub fn batch(mut self) -> Ssh {
        self.identity.push("-oBatchMode=yes".into());
        self
    }

    pub fn probe(&self, script: &str) -> Result<proc::Bounded> {
        self.script_attempt(script, true)
    }

    pub fn probe_direct(&self, script: &str) -> Result<proc::Bounded> {
        self.script_attempt(script, false)
    }

    // Tunnels use this too: a forward handed to the shared master outlives every ulak process.
    pub fn direct_command(&self) -> Command {
        let mut c = Command::new("ssh");
        c.args(["-o", "ControlMaster=no", "-S", "none"]);
        for o in LINK_OPTS {
            c.arg("-o").arg(o);
        }
        c.args(&self.identity);
        c
    }

    fn script_attempt(&self, script: &str, multiplex: bool) -> Result<proc::Bounded> {
        let mut cmd = if multiplex {
            self.command()
        } else {
            self.direct_command()
        };
        cmd.arg("--").arg(&self.dest).arg("sh -s");
        let out = proc::run_bounded(&mut cmd, Some(script.as_bytes().to_vec()), proc::SCRIPT)?;
        let mut argv: Vec<String> = vec![cmd.get_program().to_string_lossy().into_owned()];
        argv.extend(cmd.get_args().map(|a| a.to_string_lossy().into_owned()));
        argv.push(format!("<<stdin: {}>>", script.trim()));
        crate::audit::record("ssh", &argv, out.status.code());
        Ok(out)
    }

    pub fn run_checked(&self, script: &str, what: &str) -> Result<Output> {
        let out = self.run_script(script)?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stderr = stderr.trim();
            return Err(connect_fail(&self.dest, what, out.status.code(), stderr));
        }
        Ok(out)
    }

    // The master is keyed on the destination alone: this ends it for every project and rsync on it.
    pub fn close_master(&self) {
        let mut cmd = Command::new("ssh");
        cmd.args(["-o", &format!("ControlPath={}", self.control_path())])
            .args(["-O", "exit", "--"])
            .arg(&self.dest);
        let code = proc::run_bounded(&mut cmd, None, proc::PROBE)
            .ok()
            .and_then(|b| b.status.code());
        crate::audit::record_command("ssh", &cmd, code);
    }

    // rsync re-splits `-e` on whitespace honoring quotes, so every word goes through `rsync_quote`.
    pub fn rsync_transport(&self) -> String {
        let quoted = rsync_quote(&format!("ControlPath={}", self.control_path()));
        let link = LINK_OPTS
            .iter()
            .map(|k| format!(" -o {k}"))
            .collect::<String>();
        let identity = self
            .identity
            .iter()
            .map(|a| format!(" {}", rsync_quote(a)))
            .collect::<String>();
        format!(
            "ssh -o ControlMaster=auto -o {quoted} -o ControlPersist={CONTROL_PERSIST}{link}{identity}"
        )
    }
}

fn control_dir() -> Result<PathBuf> {
    const MAX_DIR_LEN: usize = 69; // 69 + 1 + 16 + 17 ≤ 103

    let candidates = [
        std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(|x| PathBuf::from(x).join("ulak")),
        std::env::var_os("TMPDIR")
            .filter(|v| !v.is_empty())
            .map(|t| PathBuf::from(t).join("ulak-ctl")),
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(|h| PathBuf::from(h).join(".ulak/ctl")),
    ];
    let base = candidates
        .into_iter()
        .flatten()
        .find(|p| p.as_os_str().len() <= MAX_DIR_LEN)
        .ok_or_else(|| {
            fail!("cannot find a short enough directory for ssh control sockets")
                .now("set XDG_RUNTIME_DIR to a short private path, e.g. /tmp/run-$USER")
                .into_err()
        })?;

    // 0700: a control socket anyone can reach is a shell on the server.
    crate::invocation::private_dir(&base).map_err(|e| {
        fail!(
            "cannot prepare the ssh control directory {}: {e}",
            base.display()
        )
        .now("check its ownership, or point XDG_RUNTIME_DIR at a private path you own")
        .into_err()
    })?;
    Ok(base)
}

// A leading `~/` stays unquoted so `-v ~/data:/app` still names the server's home; any other
// `~` is quoted, since the remote shell would expand it.
pub fn sh_quote(s: &str) -> String {
    let body = s.strip_prefix("~/").unwrap_or(s);
    if !s.is_empty()
        && body.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'/' | b'-' | b'_' | b':' | b'@')
        })
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn dead_link(dest: &str, limit: Duration) -> anyhow::Error {
    fail!(
        "{dest} did not answer within {}s, twice — the connection is not usable right now",
        limit.as_secs()
    )
    .now(format!(
        "test it by hand: ssh -o ConnectTimeout=10 {dest} true"
    ))
    .now("if you just woke the laptop or changed networks, run the command again — the stale connection has already been dropped")
    .maybe_now(crate::management::retirement_step(dest))
    .into_err()
}

fn connect_fail(dest: &str, what: &str, code: Option<i32>, stderr: &str) -> anyhow::Error {
    let detail = if stderr.is_empty() {
        String::new()
    } else {
        format!(": {stderr}")
    };
    let mut f = fail!(
        "{what} failed on {dest} (ssh exit {}){detail}",
        code.map(|c| c.to_string()).unwrap_or_else(|| "?".into())
    );
    if code == Some(255) {
        f = f
            .now(format!("check the connection by hand: ssh {dest} true"))
            .now("if the host is unknown, add it to ~/.ssh/config, then rerun")
            .maybe_now(crate::management::retirement_step(dest));
    } else {
        f = f.now(format!("inspect the server side: ssh {dest}"));
    }
    f.into_err()
}

// StrictHostKeyChecking is never relaxed here, in any mode: unknown hosts are refused.
fn identity_args(
    env: &BTreeMap<String, String>,
    interactive: bool,
    dir: &Path,
) -> Result<Vec<String>> {
    let mut args = Vec::new();

    let content = env.get("ULAK_SSH_KEY").filter(|v| !v.is_empty());
    let path = env.get("ULAK_SSH_KEY_FILE").filter(|v| !v.is_empty());
    if content.is_some() && path.is_some() {
        return Err(fail!("ULAK_SSH_KEY and ULAK_SSH_KEY_FILE are both set")
            .now("keep the one that holds this run's key and unset the other")
            .into_err());
    }

    if let Some(raw) = content {
        let key = normalise_key(raw);
        check_unencrypted(&key, "ULAK_SSH_KEY")?;
        let dest = dir.join("id");
        write_secret(&dest, key.as_bytes())?;
        args.push("-i".into());
        args.push(dest.display().to_string());
    } else if let Some(raw) = path {
        let dest = PathBuf::from(raw);
        let key = std::fs::read_to_string(&dest).map_err(|e| {
            fail!("cannot read the key at {}: {e}", dest.display())
                .now("check ULAK_SSH_KEY_FILE names a readable private key")
                .into_err()
        })?;
        check_unencrypted(&key, "ULAK_SSH_KEY_FILE")?;
        args.push("-i".into());
        args.push(dest.display().to_string());
    }

    // An agent offering every identity hits "Too many authentication failures" before ours.
    if !args.is_empty() {
        args.push("-o".into());
        args.push("IdentitiesOnly=yes".into());
    }

    if let Some(hosts) = env.get("ULAK_KNOWN_HOSTS").filter(|v| !v.is_empty()) {
        let dest = dir.join("known_hosts");
        write_secret(&dest, ensure_final_newline(hosts).as_bytes())?;
        args.push("-o".into());
        args.push(format!("UserKnownHostsFile={}", dest.display()));
    }

    if !interactive {
        args.push("-o".into());
        args.push("BatchMode=yes".into());
    }
    Ok(args)
}

fn normalise_key(raw: &str) -> String {
    // OpenSSH rejects a key without its trailing LF; a single line carries literal `\n` escapes.
    let expanded = if raw.contains('\n') {
        raw.to_string()
    } else {
        raw.replace("\\n", "\n")
    };
    ensure_final_newline(&expanded)
}

fn ensure_final_newline(raw: &str) -> String {
    if raw.ends_with('\n') {
        raw.to_string()
    } else {
        format!("{raw}\n")
    }
}

// base64 of `openssh-key-v1\0` plus the length-prefixed cipher `none`: an unencrypted key.
const OPENSSH_PLAINTEXT: &str = "b3BlbnNzaC1rZXktdjEAAAAABG5vbmU";

fn check_unencrypted(key: &str, var: &str) -> Result<()> {
    let encrypted = if key.contains("Proc-Type: 4,ENCRYPTED") || key.contains("DEK-Info:") {
        true
    } else if key.contains("BEGIN OPENSSH PRIVATE KEY") {
        !key.lines().any(|l| l.trim().starts_with(OPENSSH_PLAINTEXT))
    } else {
        false
    };
    if encrypted {
        return Err(fail!("the key in {var} is protected by a passphrase")
            .now("use a key with no passphrase for unattended runs")
            .now("or load it into an agent and let Ulak use that: ssh-add <key>")
            .into_err());
    }
    Ok(())
}

fn write_secret(dest: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = dest.parent() {
        crate::invocation::private_dir(parent).map_err(|e| {
            fail!("cannot create {}: {e}", parent.display())
                .now("check that the local state directory is writable")
                .into_err()
        })?;
    }
    let tmp = dest.with_extension("tmp");
    crate::invocation::write_private(&tmp, bytes)
        .and_then(|()| std::fs::rename(&tmp, dest))
        .map_err(|e| {
            fail!("cannot write {}: {e}", dest.display())
                .now("check that the local state directory is writable")
                .into_err()
        })
}

fn identity_dir() -> Result<PathBuf> {
    let dir = crate::invocation::state_dir_required()?.join("ssh");
    Ok(dir)
}

fn rsync_quote(raw: &str) -> String {
    if raw.contains('\'') {
        format!("\"{raw}\"")
    } else {
        format!("'{raw}'")
    }
}

#[cfg(test)]
impl Ssh {
    pub(crate) fn offline(&mut self) {
        self.identity.push("-oProxyCommand=false".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake() -> Ssh {
        Ssh {
            dest: "example".into(),
            control_dir: PathBuf::from("/tmp/ulak-test"),
            identity: Vec::new(),
        }
    }

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    const PLAINTEXT_KEY: &str = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAE\n-----END OPENSSH PRIVATE KEY-----";

    #[test]
    fn an_empty_environment_adds_nothing_to_the_connection() {
        let tmp = tempfile::tempdir().unwrap();
        let args = identity_args(&BTreeMap::new(), true, tmp.path()).unwrap();
        assert!(args.is_empty(), "{args:?}");
    }

    #[test]
    fn either_door_names_the_key_and_asks_for_no_other() {
        let tmp = tempfile::tempdir().unwrap();
        let args =
            identity_args(&env(&[("ULAK_SSH_KEY", PLAINTEXT_KEY)]), true, tmp.path()).unwrap();
        assert_eq!(args[0], "-i");
        assert!(args.contains(&"IdentitiesOnly=yes".to_string()), "{args:?}");
        let written = std::fs::read_to_string(&args[1]).unwrap();
        assert!(written.starts_with("-----BEGIN OPENSSH"), "{written}");

        let on_disk = tmp.path().join("from-volume");
        std::fs::write(&on_disk, PLAINTEXT_KEY).unwrap();
        let args = identity_args(
            &env(&[("ULAK_SSH_KEY_FILE", on_disk.to_str().unwrap())]),
            true,
            tmp.path(),
        )
        .unwrap();
        assert_eq!(args[1], on_disk.display().to_string());
    }

    #[test]
    fn a_key_from_the_environment_lands_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let args =
            identity_args(&env(&[("ULAK_SSH_KEY", PLAINTEXT_KEY)]), true, tmp.path()).unwrap();
        let mode = std::fs::metadata(&args[1]).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
    }

    #[test]
    fn both_spellings_of_a_key_reach_the_same_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let multi = identity_args(
            &env(&[("ULAK_SSH_KEY", PLAINTEXT_KEY)]),
            true,
            &tmp.path().join("a"),
        )
        .unwrap();
        let escaped = identity_args(
            &env(&[("ULAK_SSH_KEY", &PLAINTEXT_KEY.replace('\n', "\\n"))]),
            true,
            &tmp.path().join("b"),
        )
        .unwrap();
        let a = std::fs::read_to_string(&multi[1]).unwrap();
        let b = std::fs::read_to_string(&escaped[1]).unwrap();
        assert_eq!(a, b);
        assert!(a.ends_with('\n'), "OpenSSH rejects a key with no final LF");
    }

    #[test]
    fn naming_two_keys_is_refused_rather_than_resolved() {
        let tmp = tempfile::tempdir().unwrap();
        let err = identity_args(
            &env(&[("ULAK_SSH_KEY", PLAINTEXT_KEY), ("ULAK_SSH_KEY_FILE", "/k")]),
            true,
            tmp.path(),
        )
        .unwrap_err();
        let err = crate::ui::flatten(&err);
        assert!(
            err.contains("ULAK_SSH_KEY") && err.contains("ULAK_SSH_KEY_FILE"),
            "{err}"
        );
    }

    #[test]
    fn an_encrypted_key_is_refused_by_name_in_both_encodings() {
        let tmp = tempfile::tempdir().unwrap();
        let openssh = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAAC2FlczI1Ni1jdHI\n-----END OPENSSH PRIVATE KEY-----";
        let old_pem = "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,1\n\nabc\n-----END RSA PRIVATE KEY-----";
        for key in [openssh, old_pem] {
            let err = identity_args(&env(&[("ULAK_SSH_KEY", key)]), true, tmp.path()).unwrap_err();
            let err = crate::ui::flatten(&err);
            assert!(
                err.contains("passphrase") && err.contains("ssh-add"),
                "{err}"
            );
        }
        assert!(check_unencrypted(PLAINTEXT_KEY, "ULAK_SSH_KEY").is_ok());
    }

    #[test]
    fn a_key_in_neither_known_encoding_is_taken_as_unencrypted() {
        const CLASSIC: &str =
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\n-----END RSA PRIVATE KEY-----\n";
        for key in [
            CLASSIC,
            "-----BEGIN EC PRIVATE KEY-----\nMHcCAQEEIA\n-----END EC PRIVATE KEY-----\n",
            "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2Vw\n-----END PRIVATE KEY-----\n",
        ] {
            assert!(check_unencrypted(key, "ULAK_SSH_KEY").is_ok(), "{key}");
        }
        let tmp = tempfile::tempdir().unwrap();
        let args = identity_args(&env(&[("ULAK_SSH_KEY", CLASSIC)]), true, tmp.path()).unwrap();
        assert_eq!(args[0], "-i");
        assert_eq!(std::fs::read_to_string(&args[1]).unwrap(), CLASSIC);
    }

    #[test]
    fn an_encrypted_key_is_refused_through_the_file_door_too() {
        let tmp = tempfile::tempdir().unwrap();
        for (name, key) in [
            (
                "old-pem",
                "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,1\n\nabc\n-----END RSA PRIVATE KEY-----\n",
            ),
            (
                "openssh",
                "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAAC2FlczI1Ni1jdHI\n-----END OPENSSH PRIVATE KEY-----\n",
            ),
        ] {
            let on_disk = tmp.path().join(name);
            std::fs::write(&on_disk, key).unwrap();
            let err = identity_args(
                &env(&[("ULAK_SSH_KEY_FILE", on_disk.to_str().unwrap())]),
                true,
                tmp.path(),
            )
            .unwrap_err();
            let err = crate::ui::flatten(&err);
            assert!(
                err.contains("passphrase") && err.contains("ssh-add"),
                "{err}"
            );
            assert!(err.contains("ULAK_SSH_KEY_FILE"), "{err}");
        }
    }

    #[test]
    fn a_value_that_already_ends_in_a_newline_does_not_gain_a_second() {
        let tmp = tempfile::tempdir().unwrap();
        let terminated = format!("{PLAINTEXT_KEY}\n");

        let on_disk = tmp.path().join("from-volume");
        std::fs::write(&on_disk, &terminated).unwrap();
        let by_path = identity_args(
            &env(&[("ULAK_SSH_KEY_FILE", on_disk.to_str().unwrap())]),
            true,
            tmp.path(),
        )
        .unwrap();
        let by_content = identity_args(
            &env(&[("ULAK_SSH_KEY", terminated.as_str())]),
            true,
            tmp.path(),
        )
        .unwrap();
        let written = std::fs::read_to_string(&by_content[1]).unwrap();
        assert_eq!(written, std::fs::read_to_string(&by_path[1]).unwrap());
        assert_eq!(written, terminated);

        let args = identity_args(
            &env(&[("ULAK_KNOWN_HOSTS", "server ssh-ed25519 AAAA\n")]),
            true,
            tmp.path(),
        )
        .unwrap();
        assert!(args.join(" ").contains("UserKnownHostsFile="), "{args:?}");
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("known_hosts")).unwrap(),
            "server ssh-ed25519 AAAA\n"
        );
    }

    #[test]
    fn host_keys_are_pinned_and_checking_is_never_relaxed() {
        let tmp = tempfile::tempdir().unwrap();
        let args = identity_args(
            &env(&[("ULAK_KNOWN_HOSTS", "server ssh-ed25519 AAAA")]),
            true,
            tmp.path(),
        )
        .unwrap();
        let joined = args.join(" ");
        assert!(joined.contains("UserKnownHostsFile="), "{joined}");
        let written = std::fs::read_to_string(tmp.path().join("known_hosts")).unwrap();
        assert_eq!(written, "server ssh-ed25519 AAAA\n");

        for env in [
            BTreeMap::new(),
            env(&[
                ("ULAK_KNOWN_HOSTS", "h k v"),
                ("ULAK_SSH_KEY", PLAINTEXT_KEY),
            ]),
        ] {
            for interactive in [true, false] {
                let args = identity_args(&env, interactive, tmp.path())
                    .unwrap()
                    .join(" ");
                assert!(!args.contains("StrictHostKeyChecking"), "{args}");
            }
        }
    }

    #[test]
    fn a_run_with_no_terminal_refuses_to_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let headless = identity_args(&BTreeMap::new(), false, tmp.path()).unwrap();
        assert_eq!(headless, ["-o", "BatchMode=yes"]);
        assert!(
            identity_args(&BTreeMap::new(), true, tmp.path())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn rsync_shares_the_identity_and_quotes_every_word_of_it() {
        let mut ssh = fake();
        ssh.identity = vec![
            "-i".into(),
            "/keys/with a space/id".into(),
            "-o".into(),
            "IdentitiesOnly=yes".into(),
        ];
        let transport = ssh.rsync_transport();
        assert!(transport.contains("'/keys/with a space/id'"), "{transport}");
        assert!(transport.contains("'IdentitiesOnly=yes'"), "{transport}");
        assert_eq!(rsync_quote("has'apostrophe"), "\"has'apostrophe\"");
    }

    #[test]
    fn the_ssh_side_carries_the_identity_too() {
        let mut ssh = fake();
        ssh.identity = vec![
            "-i".into(),
            "/keys/id".into(),
            "-o".into(),
            "IdentitiesOnly=yes".into(),
        ];
        let args = ssh.multiplex_args().join(" ");
        assert!(args.contains("-i /keys/id"), "{args}");
        assert!(args.contains("IdentitiesOnly=yes"), "{args}");
        assert!(args.contains("ConnectTimeout=10"), "{args}");
    }

    #[test]
    fn a_connection_built_from_the_environment_carries_the_key_and_batch_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let ssh = Ssh::new_in(
            "example",
            &env(&[("ULAK_SSH_KEY", PLAINTEXT_KEY)]),
            false,
            tmp.path(),
        )
        .unwrap();
        let key = tmp.path().join("id");
        let argv: Vec<String> = ssh
            .command()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(argv.contains(&"-i".to_string()), "{argv:?}");
        assert!(argv.contains(&key.display().to_string()), "{argv:?}");
        assert!(argv.contains(&"IdentitiesOnly=yes".to_string()), "{argv:?}");
        assert!(argv.contains(&"BatchMode=yes".to_string()), "{argv:?}");
        assert!(
            std::fs::read_to_string(&key)
                .unwrap()
                .starts_with("-----BEGIN OPENSSH"),
            "the key named on the command line is not the one from the environment"
        );
        let transport = ssh.rsync_transport();
        assert!(transport.contains("'BatchMode=yes'"), "{transport}");
    }

    #[test]
    fn a_key_file_that_is_not_there_is_refused_by_path() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("never-mounted/id");
        let err = identity_args(
            &env(&[("ULAK_SSH_KEY_FILE", missing.to_str().unwrap())]),
            true,
            tmp.path(),
        )
        .unwrap_err();
        let err = crate::ui::flatten(&err);
        assert!(err.contains("never-mounted/id"), "{err}");
        assert!(err.contains("ULAK_SSH_KEY_FILE"), "{err}");
    }

    #[test]
    fn every_connection_carries_the_link_options() {
        let ssh = fake();
        let args = ssh.multiplex_args().join(" ");
        let transport = ssh.rsync_transport();
        for opt in [
            "ConnectTimeout=10",
            "ServerAliveInterval=15",
            "ServerAliveCountMax=4",
            "Compression=yes",
        ] {
            assert!(args.contains(opt), "ssh args lost {opt}: {args}");
            assert!(
                transport.contains(opt),
                "the rsync transport lost {opt}: {transport}"
            );
        }
    }

    #[test]
    fn the_unmultiplexed_retry_is_not_bare() {
        let argv: Vec<String> = fake()
            .direct_command()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(argv.contains(&"ConnectTimeout=10".to_string()), "{argv:?}");
        assert!(
            argv.contains(&"ServerAliveInterval=15".to_string()),
            "{argv:?}"
        );
        assert!(argv.contains(&"none".to_string()), "{argv:?}");
        assert!(argv.contains(&"ControlMaster=no".to_string()), "{argv:?}");
    }

    #[test]
    fn the_unmultiplexed_command_carries_the_configured_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let ssh = Ssh::new_in(
            "example",
            &env(&[
                ("ULAK_SSH_KEY", PLAINTEXT_KEY),
                ("ULAK_KNOWN_HOSTS", "example ssh-ed25519 AAAA\n"),
            ]),
            false,
            tmp.path(),
        )
        .unwrap()
        .batch();
        let argv: Vec<String> = ssh
            .direct_command()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(argv.contains(&"-i".to_string()), "{argv:?}");
        assert!(argv.contains(&"IdentitiesOnly=yes".to_string()), "{argv:?}");
        assert!(
            argv.iter().any(|a| a.starts_with("UserKnownHostsFile=")),
            "{argv:?}"
        );
        assert!(argv.contains(&"-oBatchMode=yes".to_string()), "{argv:?}");
    }

    #[test]
    fn the_link_runs_with_exactly_the_arguments_ssh_would_have_had() {
        let args = |cmd: &Command| -> Vec<String> {
            cmd.get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let plain = fake();
        let via = plain.command_via(Some(PathBuf::from("/opt/ulak/bin/ulak")));
        assert_eq!(via.get_program(), "/opt/ulak/bin/ulak");
        let mut expected = vec![crate::link::SUBCOMMAND.to_string()];
        expected.extend(args(&plain.command()));
        assert_eq!(args(&via), expected);
        assert_eq!(plain.command().get_program(), "ssh");
        assert_eq!(plain.direct_command().get_program(), "ssh");
    }

    #[test]
    fn every_command_through_the_master_is_one_the_link_carries() {
        let tmp = tempfile::tempdir().unwrap();
        let identities = [
            env(&[]),
            env(&[
                ("ULAK_SSH_KEY", PLAINTEXT_KEY),
                ("ULAK_KNOWN_HOSTS", "server ssh-ed25519 AAAA\n"),
            ]),
        ];
        for (i, identity) in identities.iter().enumerate() {
            let ssh = Ssh::new_in("example", identity, false, tmp.path())
                .unwrap()
                .batch();
            for tty in [None, Some("-t"), Some("-T")] {
                let mut cmd = ssh.command();
                cmd.args(tty).arg("--").arg(&ssh.dest).arg("docker ps");
                let args: Vec<String> = cmd
                    .get_args()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect();
                assert!(crate::link::carries(&args), "identity {i}: {args:?}");
            }
        }
        let mut direct = fake().direct_command();
        direct.arg("--").arg("example").arg("docker ps");
        let args: Vec<String> = direct
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!crate::link::carries(&args), "{args:?}");
    }

    #[test]
    fn a_swept_runtime_directory_does_not_end_the_service() {
        let dir = std::env::temp_dir().join(format!("ulak-ctl-{}", std::process::id()));
        let ssh = Ssh {
            dest: "example".into(),
            control_dir: dir.clone(),
            identity: Vec::new(),
        };
        let _ = ssh.control_path();
        assert!(dir.is_dir());

        std::fs::remove_dir_all(&dir).unwrap();
        let path = ssh.control_path();
        assert!(
            dir.is_dir(),
            "the control directory must come back, or every later ssh fails"
        );
        assert!(path.starts_with(&dir.display().to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quoting_covers_shell_metacharacters() {
        assert_eq!(sh_quote("simple-path_1.txt"), "simple-path_1.txt");
        assert_eq!(sh_quote("has space"), "'has space'");
        assert_eq!(sh_quote("it's"), "'it'\\''s'");
        assert_eq!(sh_quote("$HOME;rm -rf"), "'$HOME;rm -rf'");
        assert_eq!(sh_quote(""), "''");
    }

    #[test]
    fn only_a_leading_tilde_slash_is_left_for_the_server_to_expand() {
        assert_eq!(sh_quote("~/data:/app"), "~/data:/app");
        assert_eq!(sh_quote("~/x"), "~/x");

        assert_eq!(sh_quote("~"), "'~'");
        assert_eq!(sh_quote("~root/x"), "'~root/x'");
        assert_eq!(sh_quote("a~b"), "'a~b'");
        assert_eq!(sh_quote("~/a b"), "'~/a b'");
    }
}
