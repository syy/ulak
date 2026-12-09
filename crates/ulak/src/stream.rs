//! A persistent SSH channel for small regular files that sync.rs selected.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::proc::Budget;
use crate::selection::Stamp;
use crate::ssh::{Ssh, sh_quote};
use crate::ui::{self, fail};

const HELPER: &str = include_str!("stream.py");
const MAX_FILE: u64 = 1024 * 1024;
const MAX_BATCH: usize = 8 * MAX_FILE as usize;
const MAX_HEADER: usize = 65536;

const FENCE: &str = r#"import os,sys,fcntl
control=os.open(sys.argv[1],os.O_RDONLY|os.O_DIRECTORY|os.O_NOFOLLOW)
try:
 lock=os.open('stream.lock',os.O_RDWR|os.O_NOFOLLOW,dir_fd=control)
 fcntl.flock(lock,fcntl.LOCK_EX)
 for name in os.listdir(control):
  if name.startswith('stream-') and name.endswith('.lease'):
   try: os.unlink(name,dir_fd=control)
   except FileNotFoundError: pass
finally:
 os.close(control)
"#;

// Beside the project, not in rsync's partial dir, where a project file could collide.
fn control(workspace: &str) -> String {
    format!("{workspace}/.stream")
}

/// Also run by `workspace::ensure_workspace`: killing local ssh cannot revoke bytes
/// buffered remotely, so rsync must never write behind a live lease.
pub fn fence_script(workspace: &str) -> String {
    let root = control(workspace);
    format!(
        "if [ -e {marker} ]; then python3 -c {code} {root}; fi",
        marker = sh_quote(&format!("{root}/stream.lock")),
        code = sh_quote(FENCE),
        root = sh_quote(&root),
    )
}

pub fn fence(ssh: &Ssh, workspace: &str, budget: &Budget) -> Result<()> {
    let script = fence_script(workspace);
    let mut command = ssh.command();
    command.arg("--").arg(&ssh.dest).arg("sh -s");
    let out =
        crate::proc::run_bounded(&mut command, Some(script.into_bytes()), budget.remaining())?;
    crate::audit::record_command("ssh-stream-fence", &command, out.status.code());
    if out.timed_out || !out.status.success() {
        return Err(transport_error(
            "could not retire the server's previous transfer leases",
        ));
    }
    Ok(())
}

#[derive(Serialize)]
struct Entry {
    op: &'static str,
    path: String,
    size: usize,
    mode: u32,
    modified: (i64, i64),
    guarded: bool,
    expected: Option<String>,
    content: String,
}

pub struct Batch {
    entries: Vec<Entry>,
    bytes: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum NotAdded {
    /// Sent on a later turn, never through rsync, which would upload whichever version
    /// it read.
    Moving,
    Unfit,
}

impl Batch {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            bytes: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn add(
        &mut self,
        anchor: &Path,
        path: &Path,
        expected: &Stamp,
        create: bool,
    ) -> Result<(), NotAdded> {
        if self.entries.len() >= 64 {
            return Err(NotAdded::Unfit);
        }
        let name = crate::invocation::anchor_rel(anchor, path).ok_or(NotAdded::Unfit)?;
        // Before the stamp check: a symlink's stamp never matches the file it reaches,
        // and symlinks are rsync's (`--links`).
        if !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
            return Err(NotAdded::Unfit);
        }
        let file = File::open(path).map_err(|_| NotAdded::Unfit)?;
        let before = file.metadata().map_err(|_| NotAdded::Unfit)?;
        if !before.is_file() || before.len() > MAX_FILE {
            return Err(NotAdded::Unfit);
        }
        if Stamp::from_metadata(&before) != *expected {
            return Err(NotAdded::Moving);
        }
        if self.bytes.len() + before.len() as usize > MAX_BATCH {
            return Err(NotAdded::Unfit);
        }
        let start = self.bytes.len();
        if (&file)
            .take(MAX_FILE + 1)
            .read_to_end(&mut self.bytes)
            .is_err()
        {
            self.bytes.truncate(start);
            return Err(NotAdded::Unfit);
        }
        if self.bytes.len() - start != before.len() as usize
            || file
                .metadata()
                .ok()
                .map(|m| Stamp::from_metadata(&m))
                .as_ref()
                != Some(expected)
            || Stamp::read(path).as_ref() != Some(expected)
        {
            self.bytes.truncate(start);
            return Err(NotAdded::Moving);
        }
        self.entries.push(Entry {
            op: if create { "create" } else { "replace" },
            path: name,
            size: before.len() as usize,
            mode: before.mode() & 0o7777,
            modified: (before.mtime(), before.mtime_nsec()),
            guarded: false,
            expected: None,
            content: crate::baseline::regular(&self.bytes[start..], before.mode()),
        });
        Ok(())
    }

    pub fn read(&mut self, name: String) -> Option<()> {
        if self.entries.len() >= 64 {
            return None;
        }
        self.entries.push(Entry {
            op: "read",
            path: name,
            size: 0,
            mode: 0,
            modified: (0, 0),
            guarded: false,
            expected: None,
            content: String::new(),
        });
        Some(())
    }

    pub fn unlink(&mut self, name: String, expected: Option<String>) -> Option<()> {
        if self.entries.len() >= 64 {
            return None;
        }
        self.entries.push(Entry {
            op: "unlink",
            path: name,
            size: 0,
            mode: 0,
            modified: (0, 0),
            guarded: true,
            expected,
            content: String::new(),
        });
        Some(())
    }

    pub fn guard(&mut self, common: &crate::baseline::Contents) {
        for entry in self.entries.iter_mut().filter(|e| e.op == "replace") {
            entry.guarded = true;
            entry.expected = common.get(&entry.path).cloned().flatten();
        }
    }

    pub fn contents(&self) -> crate::baseline::Contents {
        self.entries
            .iter()
            .filter(|e| e.op != "read")
            .map(|e| {
                (
                    e.path.clone(),
                    (e.op != "unlink").then(|| e.content.clone()),
                )
            })
            .collect()
    }

    pub fn written(&self) -> Vec<Vec<u8>> {
        self.entries
            .iter()
            .filter(|e| e.op != "unlink" && e.op != "read")
            .map(|e| e.path.clone().into_bytes())
            .collect()
    }
}

pub struct Pulled {
    pub path: String,
    pub mode: u32,
    pub modified: (i64, i64),
    pub content: String,
    pub bytes: Vec<u8>,
    pub parents: Vec<u32>,
}

// Modes are set when `land` returns, not as each directory is made: a mode without
// owner write would block the staging directory and the file below.
struct ServerModes(Vec<(crate::dirfd::Dir, u32)>);

impl Drop for ServerModes {
    fn drop(&mut self) {
        for (dir, mode) in &self.0 {
            let _ = dir.set_mode(*mode);
        }
    }
}

/// Lands only over the stamp sync.rs selected (`expected`) or into a still-absent
/// name; otherwise leaves the tree untouched and returns None.
pub fn land(anchor: &Path, pulled: &Pulled, expected: Option<&Stamp>) -> Result<Option<Stamp>> {
    use crate::dirfd::{Dir, Entry};
    if crate::baseline::regular(&pulled.bytes, pulled.mode) != pulled.content {
        return Err(transport_error("pulled bytes differ from their receipt"));
    }
    let rel = Path::new(&pulled.path);
    if rel
        .components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(transport_error("pulled path escapes the workspace"));
    }
    let (Some(parent_rel), Some(name)) = (rel.parent(), rel.file_name()) else {
        return Err(transport_error("pulled path escapes the workspace"));
    };
    let refuse = |why: &str| {
        ui::warn(&format!("sync: {} not brought home — {why}", pulled.path));
        Ok(None)
    };
    // Held open from the anchor down (dirfd.rs): the directory checked is the one written.
    let mut parent = match Dir::open(anchor) {
        Ok(dir) => dir,
        Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR)) => {
            return refuse("the project directory was replaced by a symlink");
        }
        Err(e) => return Err(e.into()),
    };
    let mut made = ServerModes(Vec::new());
    for (depth, component) in parent_rel.components().enumerate() {
        match parent.child(component.as_os_str())? {
            Some((dir, created)) => {
                if created && let Some(&mode) = pulled.parents.get(depth) {
                    made.0.push((dir.try_clone()?, mode));
                }
                parent = dir;
            }
            None => return refuse("a parent here is a symlink or not a directory"),
        }
    }
    let stamp = |dir: &Dir| -> Result<Option<Option<Stamp>>> {
        Ok(match dir.entry(name)? {
            Entry::Absent => Some(None),
            Entry::Present(Some(m)) => Some(Some(Stamp::from_metadata(&m))),
            Entry::Present(None) => None,
        })
    };
    let guard = |current: Option<Option<Stamp>>| match (expected, current) {
        (Some(e), Some(Some(c))) => *e == c,
        (None, Some(None)) => true,
        _ => false,
    };
    if !guard(stamp(&parent)?) {
        return Ok(None);
    }
    let staging_name = std::ffi::OsStr::new(".ulak-partial");
    let Some((staging, created_staging)) = parent.child(staging_name)? else {
        return refuse("the staging path beside it is not a directory");
    };
    let temporary = format!("pull-{}", crate::hashid::uuid_v4()?);
    let temporary = std::ffi::OsStr::new(&temporary);
    let landed = (|| -> Result<bool> {
        let mut file = staging.create(temporary, 0o600)?;
        std::io::Write::write_all(&mut file, &pulled.bytes)?;
        file.set_permissions(std::fs::Permissions::from_mode(pulled.mode))?;
        let (secs, nanos) = pulled.modified;
        let mtime = std::time::UNIX_EPOCH
            + std::time::Duration::new(secs.max(0) as u64, nanos.clamp(0, 999_999_999) as u32);
        file.set_modified(mtime)?;
        drop(file);
        if !guard(stamp(&parent)?) {
            return Ok(false);
        }
        if expected.is_some() {
            staging.rename(temporary, &parent, name)?;
        } else {
            staging.link(temporary, &parent, name)?;
        }
        Ok(true)
    })();
    let _ = staging.unlink(temporary);
    drop(staging);
    if created_staging {
        let _ = parent.rmdir(staging_name);
    }
    if !landed? {
        return Ok(None);
    }
    Ok(stamp(&parent)?.flatten())
}

/// `refused` non-empty means nothing at all was applied.
#[derive(Default)]
pub struct Applied {
    pub changed: Vec<String>,
    pub deleted: Vec<String>,
    pub refused: Vec<(String, String)>,
    pub pulled: Vec<Pulled>,
}

/// The fd must hold the regular inode sync.rs selected before any byte is read, so a
/// swapped-in symlink can never send its target.
pub fn prepare(anchor: &Path, changed: &BTreeMap<PathBuf, Stamp>) -> (Option<Batch>, Vec<PathBuf>) {
    let mut moving = Vec::new();
    if changed.is_empty() || changed.len() > 64 {
        return (None, moving);
    }
    let mut batch = Batch::new();
    let mut fits = true;
    for (path, expected) in changed {
        match batch.add(anchor, path, expected, false) {
            Ok(()) => {}
            Err(NotAdded::Moving) => moving.push(path.clone()),
            Err(NotAdded::Unfit) => fits = false,
        }
    }
    (fits.then_some(batch), moving)
}

#[derive(Deserialize)]
#[serde(default)]
struct Receipt {
    version: u32,
    id: u64,
    changed: Vec<String>,
    deleted: Vec<String>,
    refused: Vec<Refusal>,
    reads: Vec<ReadHead>,
    error: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Refusal {
    path: String,
    reason: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ReadHead {
    path: String,
    size: usize,
    mode: u32,
    modified: (i64, i64),
    content: String,
    parents: Vec<u32>,
}

impl Default for Receipt {
    fn default() -> Self {
        Self {
            version: 0,
            id: 0,
            changed: Vec::new(),
            deleted: Vec::new(),
            refused: Vec::new(),
            reads: Vec::new(),
            error: Some("incomplete receipt".into()),
        }
    }
}

struct Exchange {
    payload: Vec<u8>,
    reply: Sender<std::io::Result<(Receipt, Vec<u8>)>>,
}

pub struct Client {
    child: Child,
    command: Command,
    requests: Sender<Exchange>,
    next: u64,
}

fn receipt(reader: &mut impl BufRead) -> std::io::Result<(Receipt, Vec<u8>)> {
    let mut line = Vec::new();
    reader
        .take((MAX_HEADER + 1) as u64)
        .read_until(b'\n', &mut line)?;
    if line.len() > MAX_HEADER || !line.ends_with(b"\n") {
        return Err(std::io::Error::other(
            "incomplete or oversized sync receipt",
        ));
    }
    let receipt: Receipt = serde_json::from_slice(&line).map_err(std::io::Error::other)?;
    let total: usize = receipt.reads.iter().map(|r| r.size).sum();
    if total > MAX_BATCH || receipt.reads.iter().any(|r| r.size > MAX_FILE as usize) {
        return Err(std::io::Error::other("read payload exceeds protocol limit"));
    }
    let mut bytes = vec![0; total];
    reader.read_exact(&mut bytes)?;
    Ok((receipt, bytes))
}

impl Client {
    pub fn connect(ssh: &Ssh, root: &str, workspace: &str, budget: &Budget) -> Result<Self> {
        let bootstrap = format!("import sys; exec(sys.stdin.buffer.read({}))", HELPER.len());
        let mut command = ssh.command();
        command.arg("--").arg(&ssh.dest).arg(format!(
            "python3 -u -c {} {} {}",
            sh_quote(&bootstrap),
            sh_quote(root),
            sh_quote(&control(workspace))
        ));
        Self::spawn(command, HELPER.as_bytes().to_vec(), budget)
    }

    fn spawn(mut command: Command, startup: Vec<u8>, budget: &Budget) -> Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command
            .spawn()
            .map_err(|e| transport_error(&e.to_string()))?;
        crate::audit::record_command("ssh-stream", &command, None);
        let Some(mut input) = child.stdin.take() else {
            let _ = child.kill();
            let _ = crate::proc::wait_for(&mut child, crate::proc::PROBE);
            return Err(transport_error("missing stdin pipe"));
        };
        let Some(output) = child.stdout.take() else {
            let _ = child.kill();
            let _ = crate::proc::wait_for(&mut child, crate::proc::PROBE);
            return Err(transport_error("missing stdout pipe"));
        };
        let (requests, incoming): (Sender<Exchange>, Receiver<Exchange>) = mpsc::channel();
        thread::spawn(move || {
            let mut output = BufReader::new(output);
            for exchange in incoming {
                let answer = input
                    .write_all(&exchange.payload)
                    .and_then(|_| input.flush())
                    .and_then(|_| receipt(&mut output));
                let failed = answer.is_err();
                let _ = exchange.reply.send(answer);
                if failed {
                    break;
                }
            }
        });
        let mut client = Self {
            child,
            command,
            requests,
            next: 1,
        };
        let (hello, _) = client.exchange(startup, budget)?;
        if hello.version != 1 || hello.id != 0 || hello.error.is_some() {
            return Err(transport_error("helper did not accept protocol version 1"));
        }
        Ok(client)
    }

    fn exchange(&mut self, payload: Vec<u8>, budget: &Budget) -> Result<(Receipt, Vec<u8>)> {
        let (reply, answer) = mpsc::channel();
        self.requests
            .send(Exchange { payload, reply })
            .map_err(|e| transport_error(&e.to_string()))?;
        answer
            .recv_timeout(budget.remaining())
            .map_err(|e| transport_error(&e.to_string()))?
            .map_err(|e| transport_error(&e.to_string()))
    }

    pub fn send(&mut self, batch: Batch, budget: &Budget) -> Result<Applied> {
        let id = self.next;
        self.next += 1;
        let mut payload =
            serde_json::to_vec(&serde_json::json!({"id": id, "files": batch.entries}))?;
        if payload.len() >= MAX_HEADER {
            return Err(transport_error("selected paths exceed the header limit"));
        }
        payload.push(b'\n');
        payload.extend(batch.bytes);
        let (receipt, mut bytes) = self.exchange(payload, budget)?;
        if let Some(error) = &receipt.error {
            return Err(transport_error(error));
        }
        let named = |p: &String| batch.entries.iter().any(|e| &e.path == p);
        let asked = |p: &String| batch.entries.iter().any(|e| &e.path == p && e.op == "read");
        if receipt.version != 1
            || receipt.id != id
            || !receipt.changed.iter().all(named)
            || !receipt.deleted.iter().all(named)
            || !receipt.refused.iter().all(|r| named(&r.path))
            || !receipt.reads.iter().all(|r| asked(&r.path))
            || (!receipt.refused.is_empty()
                && !(receipt.changed.is_empty()
                    && receipt.deleted.is_empty()
                    && receipt.reads.is_empty()))
        {
            return Err(transport_error(
                "helper returned an unmatched or failed receipt",
            ));
        }
        let mut pulled = Vec::new();
        for head in receipt.reads {
            let rest = bytes.split_off(head.size.min(bytes.len()));
            pulled.push(Pulled {
                path: head.path,
                mode: head.mode,
                modified: head.modified,
                content: head.content,
                bytes: std::mem::replace(&mut bytes, rest),
                parents: head.parents,
            });
        }
        Ok(Applied {
            changed: receipt.changed,
            deleted: receipt.deleted,
            refused: receipt
                .refused
                .into_iter()
                .map(|r| (r.path, r.reason))
                .collect(),
            pulled,
        })
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let status = crate::proc::wait_for(&mut self.child, crate::proc::PROBE)
            .ok()
            .flatten()
            .and_then(|s| s.code());
        crate::audit::record_command("ssh-stream", &self.command, status);
    }
}

fn transport_error(detail: &str) -> anyhow::Error {
    fail!("persistent file transfer stopped: {detail}")
        .now("run ulak sync to reconcile the workspace with rsync")
        .into_err()
}

#[cfg(test)]
pub(crate) fn local_helper(root: &Path) -> Client {
    let mut command = python();
    command
        .args(["-u", "-c", HELPER])
        .arg(root)
        .arg(root.join(".control"));
    Client::spawn(
        command,
        Vec::new(),
        &Budget::new(std::time::Duration::from_secs(3)),
    )
    .unwrap()
}

#[cfg(test)]
pub(crate) fn local_helper_losing_receipts(root: &Path) -> Client {
    let reply = "    reply({\"version\": 1, \"id\": request[\"id\"]";
    assert_eq!(
        HELPER.matches(reply).count(),
        1,
        "the helper's receipt line moved"
    );
    let script = HELPER.replace(reply, &format!("    os._exit(0)\n{reply}"));
    let mut command = python();
    command
        .args(["-u", "-c", &script])
        .arg(root)
        .arg(root.join(".control"));
    Client::spawn(
        command,
        Vec::new(),
        &Budget::new(std::time::Duration::from_secs(3)),
    )
    .unwrap()
}

#[cfg(test)]
pub(crate) fn python() -> Command {
    static AVAILABLE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    AVAILABLE.get_or_init(|| {
        assert!(Command::new("python3").arg("--version").output()
            .is_ok_and(|out| out.status.success()),
            "server helper tests need python3: brew install python (macOS) or sudo apt-get install python3 (Debian/Ubuntu)");
    });
    Command::new("python3")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{Duration, Instant};

    fn helper(root: &Path) -> Client {
        local_helper(root)
    }

    fn batch(root: &Path, names: &[&str]) -> Batch {
        let selected = names
            .iter()
            .map(|name| {
                let p = root.join(name);
                let stamp = Stamp::read(&p).unwrap();
                (p, stamp)
            })
            .collect();
        let (batch, moving) = prepare(root, &selected);
        assert!(moving.is_empty());
        batch.unwrap()
    }

    #[test]
    fn guarded_batches_preserve_remote_edits_and_accept_an_unchanged_ancestor() {
        for remote_changed in [false, true] {
            let local = tempfile::tempdir().unwrap();
            let remote = tempfile::tempdir().unwrap();
            let destination = remote.path().join("file");
            std::fs::write(&destination, b"base").unwrap();
            let ancestor = crate::baseline::fingerprint(&destination).unwrap();
            std::fs::write(local.path().join("file"), b"edit").unwrap();
            if remote_changed {
                std::fs::write(&destination, b"work").unwrap();
            }
            let mut pending = batch(local.path(), &["file"]);
            pending.guard(&BTreeMap::from([("file".into(), ancestor)]));
            let mut client = helper(remote.path());
            let result = client
                .send(pending, &Budget::new(Duration::from_secs(3)))
                .unwrap();
            assert_eq!(result.refused.is_empty(), !remote_changed);
            assert!(result.deleted.is_empty());
            assert_eq!(
                std::fs::read(&destination).unwrap(),
                if remote_changed { b"work" } else { b"edit" }
            );
        }
    }

    #[test]
    fn repeated_writes_preserve_exact_bytes_and_do_not_replace_unchanged_files() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let names = ["empty", "utf8-ş ' [x]", "binary"];
        let payloads = [b"".as_slice(), b"new\ntext", &[0, 255, 0, 128]];
        for (name, data) in names.iter().zip(payloads) {
            std::fs::write(local.path().join(name), data).unwrap();
            std::fs::set_permissions(
                local.path().join(name),
                std::fs::Permissions::from_mode(0o640),
            )
            .unwrap();
            std::fs::write(remote.path().join(name), "old").unwrap();
        }
        let mut client = helper(remote.path());
        let got = client
            .send(
                batch(local.path(), &names),
                &Budget::new(Duration::from_secs(3)),
            )
            .unwrap();
        assert_eq!(got.changed.len(), names.len());
        let mut before = Vec::new();
        for name in names {
            let a = local.path().join(name);
            let b = remote.path().join(name);
            assert_eq!(std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap());
            let a = a.metadata().unwrap();
            let b = b.metadata().unwrap();
            assert_eq!(a.mode() & 0o7777, b.mode() & 0o7777);
            assert_eq!((a.mtime(), a.mtime_nsec()), (b.mtime(), b.mtime_nsec()));
            before.push(b.ino());
        }
        assert!(
            client
                .send(
                    batch(local.path(), &names),
                    &Budget::new(Duration::from_secs(3))
                )
                .unwrap()
                .changed
                .is_empty()
        );
        assert_eq!(
            before,
            names
                .iter()
                .map(|n| remote.path().join(n).metadata().unwrap().ino())
                .collect::<Vec<_>>()
        );
        assert!(!remote.path().join(".ulak-partial").exists());
        let scratch: Vec<_> = std::fs::read_dir(remote.path().join(".control"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            scratch.len(),
            2,
            "only the lock and this channel's lease remain"
        );
    }

    #[test]
    fn missing_files_and_symlinked_parents_or_leaves_are_never_written() {
        for scenario in ["missing", "parent", "leaf", "staging"] {
            let local = tempfile::tempdir().unwrap();
            let remote = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            std::fs::create_dir(local.path().join("dir")).unwrap();
            std::fs::write(local.path().join("dir/file"), "local").unwrap();
            std::fs::write(outside.path().join("file"), "protected").unwrap();
            if scenario == "parent" {
                symlink(outside.path(), remote.path().join("dir")).unwrap();
            } else {
                std::fs::create_dir(remote.path().join("dir")).unwrap();
                if scenario == "leaf" {
                    symlink(outside.path().join("file"), remote.path().join("dir/file")).unwrap();
                } else if scenario == "staging" {
                    std::fs::write(remote.path().join("dir/file"), "old").unwrap();
                    symlink(outside.path(), remote.path().join("dir/.ulak-partial")).unwrap();
                }
            }
            let mut client = helper(remote.path());
            let outcome = client.send(
                batch(local.path(), &["dir/file"]),
                &Budget::new(Duration::from_secs(3)),
            );
            match scenario {
                "missing" | "leaf" => {
                    let applied = outcome.unwrap_or_else(|e| panic!("{scenario}: {e}"));
                    assert!(applied.changed.is_empty(), "{scenario}");
                    assert_eq!(applied.refused.len(), 1, "{scenario}");
                }
                _ => assert!(outcome.is_err(), "{scenario}"),
            }
            assert_eq!(
                std::fs::read(outside.path().join("file")).unwrap(),
                b"protected"
            );
            if scenario == "missing" {
                assert!(!remote.path().join("dir/file").exists());
            }
            if scenario == "staging" {
                assert_eq!(
                    std::fs::read(remote.path().join("dir/file")).unwrap(),
                    b"old"
                );
            }
        }
    }

    #[test]
    fn changed_observations_and_large_files_are_not_streamed() {
        let local = tempfile::tempdir().unwrap();
        let p = local.path().join("file");
        std::fs::write(&p, "first").unwrap();
        let selected = BTreeMap::from([(p.clone(), Stamp::read(&p).unwrap())]);
        std::fs::write(&p, "second").unwrap();
        let (batch, moving) = prepare(local.path(), &selected);
        assert!(batch.is_some_and(|b| b.is_empty()), "nothing for rsync");
        assert_eq!(moving, std::slice::from_ref(&p));
        File::create(&p).unwrap().set_len(MAX_FILE + 1).unwrap();
        let selected = BTreeMap::from([(p.clone(), Stamp::read(&p).unwrap())]);
        let (batch, moving) = prepare(local.path(), &selected);
        assert!(batch.is_none(), "rsync's");
        assert!(moving.is_empty());
    }

    #[test]
    fn a_moving_file_is_left_out_whichever_way_the_rest_goes() {
        let local = tempfile::tempdir().unwrap();
        let stamped = |name: &str, bytes: &[u8]| {
            let p = local.path().join(name);
            std::fs::write(&p, bytes).unwrap();
            (p.clone(), Stamp::read(&p).unwrap())
        };
        let (a, a_stamp) = stamped("a", b"a before");
        let (b, b_stamp) = stamped("b", b"b as observed");
        std::fs::write(&a, b"a saved after it was observed").unwrap();
        let selected = BTreeMap::from([(a.clone(), a_stamp), (b.clone(), b_stamp)]);
        let (batch, moving) = prepare(local.path(), &selected);
        assert_eq!(moving, std::slice::from_ref(&a));
        let batch = batch.expect("b fits");
        assert_eq!(batch.bytes, b"b as observed", "nothing of a in the batch");
        assert_eq!(batch.written(), [b"b".to_vec()]);

        let big = local.path().join("big");
        File::create(&big).unwrap().set_len(MAX_FILE + 1).unwrap();
        let (c, c_stamp) = stamped("c", b"c before");
        std::fs::write(&c, b"c saved after it was observed").unwrap();
        let selected = BTreeMap::from([
            (big.clone(), Stamp::read(&big).unwrap()),
            (c.clone(), c_stamp),
        ]);
        let (batch, moving) = prepare(local.path(), &selected);
        assert!(batch.is_none(), "big is rsync's");
        assert_eq!(moving, [c], "c is not");
    }

    #[test]
    fn a_symlink_is_unfit_not_moving() {
        let local = tempfile::tempdir().unwrap();
        let target = local.path().join("target");
        std::fs::write(&target, b"target").unwrap();
        let link = local.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let mut batch = Batch::new();
        assert_eq!(
            batch.add(local.path(), &link, &Stamp::read(&link).unwrap(), false),
            Err(NotAdded::Unfit)
        );
        assert!(batch.is_empty());
    }

    #[test]
    fn a_revoked_channel_cannot_overwrite_a_newer_repair() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        std::fs::write(local.path().join("file"), "first").unwrap();
        std::fs::write(remote.path().join("file"), "old").unwrap();
        let mut client = helper(remote.path());
        client
            .send(
                batch(local.path(), &["file"]),
                &Budget::new(Duration::from_secs(3)),
            )
            .unwrap();
        let mut revoke = python();
        revoke
            .args(["-c", FENCE])
            .arg(remote.path().join(".control"));
        let out = crate::proc::run_bounded(&mut revoke, None, Duration::from_secs(3)).unwrap();
        assert!(out.status.success());
        std::fs::write(remote.path().join("file"), "repaired").unwrap();
        std::fs::write(local.path().join("file"), "stale channel").unwrap();
        assert!(
            client
                .send(
                    batch(local.path(), &["file"]),
                    &Budget::new(Duration::from_secs(3))
                )
                .is_err()
        );
        assert_eq!(
            std::fs::read(remote.path().join("file")).unwrap(),
            b"repaired"
        );
    }

    #[test]
    fn a_save_after_capture_remains_distinct_from_the_transferred_snapshot() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let path = local.path().join("file");
        std::fs::write(&path, "first").unwrap();
        std::fs::write(remote.path().join("file"), "old").unwrap();
        let observed = Stamp::read(&path).unwrap();
        let captured = batch(local.path(), &["file"]);
        std::fs::write(&path, "second").unwrap();
        let mut client = helper(remote.path());
        client
            .send(captured, &Budget::new(Duration::from_secs(3)))
            .unwrap();
        assert_eq!(std::fs::read(remote.path().join("file")).unwrap(), b"first");
        assert_ne!(Stamp::read(&path).unwrap(), observed);
        client
            .send(
                batch(local.path(), &["file"]),
                &Budget::new(Duration::from_secs(3)),
            )
            .unwrap();
        assert_eq!(
            std::fs::read(remote.path().join("file")).unwrap(),
            b"second"
        );
    }

    #[test]
    fn creates_and_unlinks_apply_only_when_every_item_still_matches() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        std::fs::create_dir(local.path().join("dir")).unwrap();
        std::fs::create_dir(remote.path().join("dir")).unwrap();
        std::fs::write(local.path().join("dir/new.rs"), "pub fn new() {}").unwrap();
        std::fs::set_permissions(
            local.path().join("dir/new.rs"),
            std::fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        std::fs::write(local.path().join("dir/kept.rs"), "edited").unwrap();
        std::fs::write(remote.path().join("dir/kept.rs"), "base").unwrap();
        std::fs::write(remote.path().join("dir/old.rs"), "retired").unwrap();
        std::fs::write(remote.path().join("dir/busy.rs"), "server work").unwrap();
        let base = crate::baseline::fingerprint(&remote.path().join("dir/kept.rs")).unwrap();
        let retired = crate::baseline::fingerprint(&remote.path().join("dir/old.rs")).unwrap();
        let stamp = |name: &str| Stamp::read(&local.path().join(name)).unwrap();
        let mut client = helper(remote.path());
        let budget = || Budget::new(Duration::from_secs(3));

        let mut batch = Batch::new();
        batch
            .add(
                local.path(),
                &local.path().join("dir/new.rs"),
                &stamp("dir/new.rs"),
                true,
            )
            .unwrap();
        batch
            .add(
                local.path(),
                &local.path().join("dir/kept.rs"),
                &stamp("dir/kept.rs"),
                false,
            )
            .unwrap();
        batch.unlink("dir/old.rs".into(), retired.clone()).unwrap();
        batch
            .unlink("dir/gone.rs".into(), Some("f:644:never".into()))
            .unwrap();
        batch.guard(&BTreeMap::from([("dir/kept.rs".into(), base.clone())]));
        assert_eq!(
            batch.written(),
            [b"dir/new.rs".to_vec(), b"dir/kept.rs".to_vec()]
        );
        let applied = client.send(batch, &budget()).unwrap();
        assert!(applied.refused.is_empty(), "{:?}", applied.refused);
        assert_eq!(applied.changed, ["dir/new.rs", "dir/kept.rs"]);
        assert_eq!(applied.deleted, ["dir/old.rs", "dir/gone.rs"]);
        let created = remote.path().join("dir/new.rs");
        assert_eq!(std::fs::read(&created).unwrap(), b"pub fn new() {}");
        assert_eq!(created.metadata().unwrap().mode() & 0o7777, 0o640);
        assert_eq!(
            (
                created.metadata().unwrap().mtime(),
                created.metadata().unwrap().mtime_nsec()
            ),
            (
                stamp("dir/new.rs").last_change().0,
                created.metadata().unwrap().mtime_nsec()
            )
        );
        assert_eq!(
            std::fs::read(remote.path().join("dir/kept.rs")).unwrap(),
            b"edited"
        );
        assert!(!remote.path().join("dir/old.rs").exists());
        assert!(!remote.path().join("dir/.ulak-partial").exists());

        std::fs::write(local.path().join("dir/home.rs"), "generated").unwrap();
        std::fs::write(remote.path().join("dir/home.rs"), "generated").unwrap();
        let mut batch = Batch::new();
        batch
            .add(
                local.path(),
                &local.path().join("dir/home.rs"),
                &stamp("dir/home.rs"),
                true,
            )
            .unwrap();
        let applied = client.send(batch, &budget()).unwrap();
        assert!(applied.refused.is_empty(), "{:?}", applied.refused);
        assert_eq!(
            std::fs::read(remote.path().join("dir/home.rs")).unwrap(),
            b"generated"
        );
        let (a, b) = (
            local.path().join("dir/home.rs").metadata().unwrap(),
            remote.path().join("dir/home.rs").metadata().unwrap(),
        );
        assert_eq!((a.mtime(), a.mtime_nsec()), (b.mtime(), b.mtime_nsec()));

        std::fs::write(local.path().join("dir/busy.rs"), "mine").unwrap();
        std::fs::write(local.path().join("dir/kept.rs"), "edited again").unwrap();
        let edited = crate::baseline::fingerprint(&remote.path().join("dir/kept.rs")).unwrap();
        std::fs::create_dir(local.path().join("lost")).unwrap();
        std::fs::write(local.path().join("lost/f.rs"), "x").unwrap();
        type Build<'a> = Box<dyn Fn(&mut Batch) + 'a>;
        let cases: Vec<(&str, Build)> = vec![
            (
                "exists",
                Box::new(|b: &mut Batch| {
                    b.add(
                        local.path(),
                        &local.path().join("dir/busy.rs"),
                        &stamp("dir/busy.rs"),
                        true,
                    )
                    .unwrap();
                }),
            ),
            (
                "differs",
                Box::new(|b: &mut Batch| {
                    b.unlink("dir/busy.rs".into(), base.clone()).unwrap();
                }),
            ),
            (
                "unknown ancestor",
                Box::new(|b: &mut Batch| {
                    b.unlink("dir/busy.rs".into(), None).unwrap();
                }),
            ),
            (
                "missing parent",
                Box::new(|b: &mut Batch| {
                    b.add(
                        local.path(),
                        &local.path().join("lost/f.rs"),
                        &stamp("lost/f.rs"),
                        true,
                    )
                    .unwrap();
                }),
            ),
        ];
        for (reason, build) in cases {
            let mut batch = Batch::new();
            build(&mut batch);
            batch
                .add(
                    local.path(),
                    &local.path().join("dir/kept.rs"),
                    &stamp("dir/kept.rs"),
                    false,
                )
                .unwrap();
            batch.guard(&BTreeMap::from([("dir/kept.rs".into(), edited.clone())]));
            let applied = client.send(batch, &budget()).unwrap();
            assert!(
                applied.changed.is_empty() && applied.deleted.is_empty(),
                "{reason}"
            );
            assert_eq!(applied.refused.len(), 1, "{reason}");
            assert_eq!(applied.refused[0].1, reason);
            assert_eq!(
                std::fs::read(remote.path().join("dir/kept.rs")).unwrap(),
                b"edited",
                "{reason}: a refused batch must apply nothing"
            );
            assert_eq!(
                std::fs::read(remote.path().join("dir/busy.rs")).unwrap(),
                b"server work"
            );
        }
        assert!(!remote.path().join("lost").exists());
    }

    #[test]
    fn reads_come_home_only_over_the_stamp_they_were_selected_under() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        std::fs::create_dir(local.path().join("out")).unwrap();
        std::fs::create_dir(remote.path().join("out")).unwrap();
        std::fs::write(remote.path().join("out/gen.rs"), "generated").unwrap();
        std::fs::set_permissions(
            remote.path().join("out/gen.rs"),
            std::fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        std::fs::write(remote.path().join("out/log.txt"), "server log").unwrap();
        std::fs::write(local.path().join("out/log.txt"), "old log").unwrap();
        let mut client = helper(remote.path());
        let budget = || Budget::new(Duration::from_secs(3));

        let mut batch = Batch::new();
        batch.read("out/gen.rs".into()).unwrap();
        batch.read("out/log.txt".into()).unwrap();
        let applied = client.send(batch, &budget()).unwrap();
        assert!(applied.refused.is_empty());
        assert_eq!(applied.pulled.len(), 2);
        let generated = applied
            .pulled
            .iter()
            .find(|p| p.path == "out/gen.rs")
            .unwrap();
        assert_eq!(generated.bytes, b"generated");
        assert_eq!(generated.mode, 0o640);
        assert_eq!(
            generated.content,
            crate::baseline::regular(b"generated", 0o640)
        );

        let stamp = land(local.path(), generated, None)
            .unwrap()
            .expect("absent name lands");
        assert_eq!(
            std::fs::read(local.path().join("out/gen.rs")).unwrap(),
            b"generated"
        );
        let m = local.path().join("out/gen.rs").metadata().unwrap();
        assert_eq!(m.mode() & 0o7777, 0o640);
        assert_eq!((m.mtime(), m.mtime_nsec()), generated.modified);
        assert_eq!(Stamp::read(&local.path().join("out/gen.rs")), Some(stamp));
        assert!(land(local.path(), generated, None).unwrap().is_none());

        let log = applied
            .pulled
            .iter()
            .find(|p| p.path == "out/log.txt")
            .unwrap();
        let selected = Stamp::read(&local.path().join("out/log.txt")).unwrap();
        std::fs::write(local.path().join("out/log.txt"), "edited meanwhile").unwrap();
        assert!(land(local.path(), log, Some(&selected)).unwrap().is_none());
        assert_eq!(
            std::fs::read(local.path().join("out/log.txt")).unwrap(),
            b"edited meanwhile"
        );
        let current = Stamp::read(&local.path().join("out/log.txt")).unwrap();
        assert!(land(local.path(), log, Some(&current)).unwrap().is_some());
        assert_eq!(
            std::fs::read(local.path().join("out/log.txt")).unwrap(),
            b"server log"
        );
        assert!(!local.path().join("out/.ulak-partial").exists());

        let mut batch = Batch::new();
        batch.read("out/missing.rs".into()).unwrap();
        let applied = client.send(batch, &budget()).unwrap();
        assert_eq!(applied.refused.len(), 1);
        assert!(applied.pulled.is_empty());
    }

    #[test]
    fn reads_past_the_batch_limit_are_refused_as_rsyncs_not_sent() {
        assert!(HELPER.contains("MAX_FILE = 1024 * 1024"));
        assert_eq!(MAX_FILE, 1024 * 1024);
        assert!(HELPER.contains("MAX_BATCH = 8 * MAX_FILE"));
        assert_eq!(MAX_BATCH, 8 * MAX_FILE as usize);
        let root = tempfile::tempdir().unwrap();
        let mut batch = Batch::new();
        for i in 0..9 {
            std::fs::write(
                root.path().join(format!("f{i}")),
                vec![b'x'; MAX_FILE as usize],
            )
            .unwrap();
            batch.read(format!("f{i}")).unwrap();
        }
        let applied = helper(root.path())
            .send(batch, &Budget::new(Duration::from_secs(10)))
            .unwrap();
        assert!(applied.pulled.is_empty(), "a refused batch reads nothing");
        assert_eq!(
            applied.refused,
            [("f8".to_string(), "needs rsync".to_string())]
        );

        let mut batch = Batch::new();
        for i in 0..8 {
            batch.read(format!("f{i}")).unwrap();
        }
        let applied = helper(root.path())
            .send(batch, &Budget::new(Duration::from_secs(10)))
            .unwrap();
        assert!(applied.refused.is_empty());
        assert_eq!(applied.pulled.len(), 8);
    }

    #[test]
    fn a_directory_a_pull_creates_takes_the_servers_mode() {
        use std::os::unix::fs::PermissionsExt;
        let server = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let mode =
            |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let set = |p: &std::path::Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
        };
        let sealed = server.path().join("kept/work/sealed");
        std::fs::create_dir_all(&sealed).unwrap();
        std::fs::write(sealed.join("001.sql"), b"CREATE TABLE").unwrap();
        for (dir, m) in [
            ("kept", 0o750),
            ("kept/work", 0o777),
            ("kept/work/sealed", 0o555),
        ] {
            set(&server.path().join(dir), m);
        }
        std::fs::create_dir(local.path().join("kept")).unwrap();
        set(&local.path().join("kept"), 0o700);

        let mut batch = Batch::new();
        batch.read("kept/work/sealed/001.sql".into()).unwrap();
        let applied = helper(server.path())
            .send(batch, &Budget::new(Duration::from_secs(10)))
            .unwrap();
        assert_eq!(applied.pulled[0].parents, [0o750, 0o777, 0o555]);
        assert!(
            land(local.path(), &applied.pulled[0], None)
                .unwrap()
                .is_some()
        );

        let here = local.path().join("kept/work/sealed");
        assert_eq!(
            std::fs::read(here.join("001.sql")).unwrap(),
            b"CREATE TABLE"
        );
        assert_eq!(
            mode(&local.path().join("kept")),
            0o700,
            "already here: its own"
        );
        assert_eq!(mode(&local.path().join("kept/work")), 0o777);
        assert_eq!(mode(&here), 0o555);
        assert!(!here.join(".ulak-partial").exists());
        set(&here, 0o755);
        set(&sealed, 0o755);
    }

    #[test]
    fn a_pull_lands_through_real_directories_only_and_creates_the_servers() {
        let local = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let pulled = |path: &str| Pulled {
            path: path.into(),
            mode: 0o644,
            modified: (1_700_000_000, 0),
            content: crate::baseline::regular(b"server generated code", 0o644),
            bytes: b"server generated code".to_vec(),
            parents: Vec::new(),
        };
        assert!(
            land(local.path(), &pulled("generated/new.rs"), None)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            std::fs::read(local.path().join("generated/new.rs")).unwrap(),
            b"server generated code"
        );
        assert!(!local.path().join("generated/.ulak-partial").exists());

        symlink(outside.path(), local.path().join("linked")).unwrap();
        assert!(
            land(local.path(), &pulled("linked/new.rs"), None)
                .unwrap()
                .is_none()
        );
        assert!(!outside.path().join("new.rs").exists());

        std::fs::create_dir(local.path().join("plain")).unwrap();
        symlink(outside.path(), local.path().join("plain/.ulak-partial")).unwrap();
        assert!(
            land(local.path(), &pulled("plain/new.rs"), None)
                .unwrap()
                .is_none()
        );
        assert!(!outside.path().join("new.rs").exists());
        assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());

        let base = tempfile::tempdir().unwrap();
        let anchor = base.path().join("project");
        symlink(outside.path(), &anchor).unwrap();
        assert!(
            land(&anchor, &pulled("generated.rs"), None)
                .unwrap()
                .is_none()
        );
        assert!(!outside.path().join("generated.rs").exists());

        assert!(land(local.path(), &pulled("../escape.rs"), None).is_err());
        assert!(!local.path().parent().unwrap().join("escape.rs").exists());
    }

    #[cfg(target_os = "macos")]
    fn swap(a: &std::ffi::CStr, b: &std::ffi::CStr) -> std::io::Result<()> {
        // SAFETY: two valid NUL-terminated paths.
        match unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) } {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    }

    #[cfg(target_os = "linux")]
    fn swap(a: &std::ffi::CStr, b: &std::ffi::CStr) -> std::io::Result<()> {
        // SAFETY: two valid NUL-terminated paths relative to the cwd fd.
        match unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                a.as_ptr(),
                libc::AT_FDCWD,
                b.as_ptr(),
                libc::RENAME_EXCHANGE,
            )
        } {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_parent_swapped_for_a_symlink_mid_landing_never_leaks_the_bytes() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let local = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let parent = local.path().join("generated");
        let parked = local.path().join("parked");
        std::fs::create_dir_all(parent.join(".ulak-partial")).unwrap();
        std::fs::create_dir(outside.path().join(".ulak-partial")).unwrap();
        symlink(outside.path(), &parked).unwrap();
        let running = Arc::new(AtomicBool::new(true));
        let swaps = Arc::new(AtomicUsize::new(0));
        let changer = {
            let (running, swaps) = (running.clone(), swaps.clone());
            let a = std::ffi::CString::new(parent.as_os_str().as_encoded_bytes()).unwrap();
            let b = std::ffi::CString::new(parked.as_os_str().as_encoded_bytes()).unwrap();
            std::thread::spawn(move || {
                while running.load(Ordering::Relaxed) {
                    swap(&a, &b).expect("an atomic swap of a directory and a symlink");
                    swaps.fetch_add(1, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_micros(150));
                }
            })
        };
        let bytes = vec![b'R'; 4096];
        let content = crate::baseline::regular(&bytes, 0o644);
        let mut landed = 0;
        for i in 0..2000 {
            let pulled = Pulled {
                path: format!("generated/file-{i}.rs"),
                mode: 0o644,
                modified: (1_700_000_000, 0),
                content: content.clone(),
                bytes: bytes.clone(),
                parents: Vec::new(),
            };
            if matches!(land(local.path(), &pulled, None), Ok(Some(_))) {
                landed += 1;
            }
        }
        running.store(false, Ordering::Relaxed);
        changer.join().unwrap();
        assert!(
            swaps.load(Ordering::Relaxed) > 100,
            "the parent was hardly swapped"
        );
        assert!(
            landed > 0,
            "no pull landed at all: the accepting half never ran"
        );
        let leaked: Vec<_> = std::fs::read_dir(outside.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n != ".ulak-partial")
            .collect();
        assert!(
            leaked.is_empty(),
            "pulled bytes landed outside the workspace: {leaked:?}"
        );
        assert!(
            std::fs::read_dir(outside.path().join(".ulak-partial"))
                .unwrap()
                .next()
                .is_none(),
            "nothing was even staged outside the workspace"
        );
    }

    #[test]
    fn a_silent_helper_is_killed_at_the_exchange_deadline() {
        let mut command = python();
        command.args(["-c", "import time; time.sleep(60)"]);
        let start = Instant::now();
        assert!(
            Client::spawn(command, Vec::new(), &Budget::new(Duration::from_millis(50))).is_err()
        );
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
