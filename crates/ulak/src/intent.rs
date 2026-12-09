//! The file contract between the CLI and the service: one writer per JSON file.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::WorkspaceStateKey;
use crate::invocation::Invocation;

pub const SCHEMA: u32 = 3;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Desired {
    pub schema: u32,
    #[serde(default)]
    pub live: bool,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub workspace_namespace: String,
    #[serde(default)]
    pub destination: String,
    #[serde(default)]
    pub identity: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub argv_globals: Vec<String>,
    #[serde(default)]
    pub compose_env: BTreeMap<String, String>,
    #[serde(default)]
    pub updated_unix: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Status {
    pub schema: u32,
    #[serde(default)]
    pub updated_unix: u64,
    #[serde(default)]
    pub connection: String,
    #[serde(default)]
    pub since_unix: u64,
    #[serde(default)]
    pub tunnels: Vec<TunnelState>,
    #[serde(default)]
    pub last_sync_unix: u64,
    #[serde(default)]
    pub pulled_total: u64,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub conflicts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reverse: Vec<ReverseState>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunnelState {
    pub port: u32,
    #[serde(default)]
    pub service: String,
    #[serde(default)]
    pub open: bool,
    // `None` means an older writer. New fields never bump SCHEMA: readers refuse newer schemas.
    #[serde(default)]
    pub service_running: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_port: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReverseState {
    pub remote_port: u32,
    pub local_port: u32,
    #[serde(default)]
    pub open: bool,
}

pub fn forward_target(service: &str, remote_port: Option<u32>) -> String {
    match (service.is_empty(), remote_port) {
        (true, Some(p)) => format!("server:{p}"),
        (true, None) => "server".to_string(),
        (false, Some(p)) => format!("{service}:{p}"),
        (false, None) => service.to_string(),
    }
}

pub fn workspace_dir(workspace_id: &str) -> Option<PathBuf> {
    let root = crate::invocation::state_dir()?.join("workspaces");
    workspace_dir_in(&root, workspace_id)
}

pub fn workspace_dir_path(workspace_id: &str) -> Option<PathBuf> {
    Some(
        crate::invocation::state_dir()?
            .join("workspaces")
            .join(workspace_id),
    )
}

fn workspace_dir_in(root: &Path, workspace_id: &str) -> Option<PathBuf> {
    let dir = root.join(workspace_id);
    crate::invocation::private_dir(&dir).ok()?;
    Some(dir)
}

pub(crate) fn workspace_state_dir(key: &WorkspaceStateKey) -> Option<PathBuf> {
    let dir = workspace_state_dir_path(key)?;
    crate::invocation::private_dir(&dir).ok()?;
    Some(dir)
}

pub(crate) fn workspace_state_dir_path(key: &WorkspaceStateKey) -> Option<PathBuf> {
    Some(
        workspace_dir_path(key.workspace_id())?
            .join("destinations")
            .join(key.destination_id()),
    )
}

pub fn stack_dir(stack_id: &str) -> Option<PathBuf> {
    let root = crate::invocation::state_dir()?.join("stacks");
    stack_dir_in(&root, stack_id)
}

pub fn stack_dir_path(stack_id: &str) -> Option<PathBuf> {
    Some(
        crate::invocation::state_dir()?
            .join("stacks")
            .join(stack_id),
    )
}

fn stack_dir_in(root: &Path, stack_id: &str) -> Option<PathBuf> {
    let dir = root.join(stack_id);
    crate::invocation::private_dir(&dir).ok()?;
    Some(dir)
}

pub fn stack_id(destination: &str, identity: &str) -> String {
    let mut key = Vec::with_capacity(destination.len() + identity.len() + 1);
    key.extend_from_slice(destination.as_bytes());
    key.push(0);
    key.extend_from_slice(identity.as_bytes());
    crate::hashid::fnv1a128_hex(&key)
}

pub const SYNCED: &str = "synced";
const DESIRED: &str = "desired.json";
const STATUS: &str = "status.json";
const NUDGE: &str = "nudge";

pub fn nudge(stack_id: &str) {
    if read_desired(stack_id).is_none() {
        return;
    }
    if let Some(dir) = stack_dir(stack_id) {
        nudge_in(&dir);
    }
}

pub fn take_nudge(stack_id: &str) -> bool {
    stack_dir_path(stack_id).is_some_and(|d| take_nudge_in(&d))
}

fn nudge_in(dir: &Path) {
    let _ = crate::invocation::write_private(&dir.join(NUDGE), b"");
}

fn take_nudge_in(dir: &Path) -> bool {
    std::fs::remove_file(dir.join(NUDGE)).is_ok()
}

pub fn stack_ids() -> Vec<String> {
    let Some(root) = crate::invocation::state_dir().map(|s| s.join("stacks")) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    ids.sort();
    ids
}

pub fn catalog() -> Vec<(String, Desired)> {
    stack_ids()
        .into_iter()
        .filter_map(|id| {
            let d = read_desired(&id)?;
            Some((id, d))
        })
        .collect()
}

pub fn read_desired(stack_id: &str) -> Option<Desired> {
    read(&stack_dir_path(stack_id)?.join(DESIRED))
}

pub fn read_status(stack_id: &str) -> Option<Status> {
    read(&stack_dir_path(stack_id)?.join(STATUS))
}

pub fn write_desired(stack_id: &str, desired: &Desired) -> std::io::Result<()> {
    let dir = stack_dir(stack_id).ok_or_else(|| {
        std::io::Error::other("HOME is not set, so ulak has nowhere to keep its state")
    })?;
    write_atomic(&dir.join(DESIRED), desired)
}

pub fn write_status(stack_id: &str, status: &Status) -> std::io::Result<()> {
    let dir = stack_dir(stack_id).ok_or_else(|| {
        std::io::Error::other("HOME is not set, so ulak has nowhere to keep its state")
    })?;
    write_atomic(&dir.join(STATUS), status)
}

#[cfg(test)]
pub fn forget_workspace(workspace_id: &str) {
    if let Some(dir) =
        crate::invocation::state_dir().map(|s| s.join("workspaces").join(workspace_id))
    {
        let _ = std::fs::remove_dir_all(&dir);
    }
    for (stack_id, desired) in catalog() {
        if desired.workspace_id == workspace_id
            && let Some(dir) = stack_dir_path(&stack_id)
        {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
#[must_use]
pub struct Retired {
    pub stacks: Vec<RetiredStack>,
    pub failures: Vec<Trouble>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RetiredStack {
    pub identity: String,
    pub destination: String,
    pub cwd: String,
    pub live: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Trouble {
    pub path: PathBuf,
    pub why: String,
}

pub fn retire_declarations(workspace_id: &str, destination: &str) -> Retired {
    retire_where(|_, desired| {
        desired.workspace_id == workspace_id && desired.destination == destination
    })
}

pub fn retire_where(select: impl Fn(&str, &Desired) -> bool) -> Retired {
    let Some(root) = crate::invocation::state_dir().map(|dir| dir.join("stacks")) else {
        return Retired::default();
    };
    retire_where_in(&root, select)
}

#[cfg(test)]
fn retire_declarations_in(root: &Path, workspace_id: &str, destination: &str) -> Retired {
    retire_where_in(root, |_, desired| {
        desired.workspace_id == workspace_id && desired.destination == destination
    })
}

fn retire_where_in(root: &Path, select: impl Fn(&str, &Desired) -> bool) -> Retired {
    let mut report = Retired::default();
    let Ok(entries) = std::fs::read_dir(root) else {
        return report;
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        let Some(desired) = read::<Desired>(&dir.join(DESIRED)) else {
            continue;
        };
        let Some(stack_id) = dir.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !select(stack_id, &desired) {
            continue;
        }
        // Only the declaration goes: receipts under `workspaces/` stay, and so does
        // `tunnels.pid`, the orphan sweep's only record of a live tunnel.
        match std::fs::remove_file(dir.join(DESIRED)) {
            Ok(()) => {
                let _ = std::fs::remove_file(dir.join(NUDGE));
                let _ = std::fs::remove_file(dir.join(STATUS));
                let _ = std::fs::remove_dir(&dir);
                report.stacks.push(RetiredStack {
                    identity: desired.identity,
                    destination: desired.destination,
                    cwd: desired.cwd,
                    live: desired.live,
                });
            }
            Err(e) => report.failures.push(Trouble {
                path: dir.join(DESIRED),
                why: e.to_string(),
            }),
        }
    }
    report.stacks.sort_by(|a, b| {
        (&a.identity, &a.destination, &a.cwd).cmp(&(&b.identity, &b.destination, &b.cwd))
    });
    report.failures.sort_by(|a, b| a.path.cmp(&b.path));
    report
}

pub fn forget_workspace_destination(key: &WorkspaceStateKey, destination: &str) {
    if let Some(dir) = workspace_state_dir_path(key) {
        let _ = std::fs::remove_dir_all(&dir);
        // UUID and anchor go with the last destination: a kept claim would skip
        // `settle_uuid`'s ownership check and adopt another machine's workspace.
        if let Some(parent) = dir.parent()
            && std::fs::remove_dir(parent).is_ok()
            && let Some(workspace) = workspace_dir_path(key.workspace_id())
        {
            let _ = std::fs::remove_dir_all(workspace);
        }
    }
    for (stack_id, desired) in catalog() {
        if desired.workspace_id == key.workspace_id()
            && desired.destination == destination
            && let Some(dir) = stack_dir_path(&stack_id)
        {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn read<T: serde::de::DeserializeOwned + HasSchema>(path: &Path) -> Option<T> {
    let bytes = std::fs::read(path).ok()?;
    match serde_json::from_slice::<T>(&bytes) {
        // A newer ulak's file is not corrupt: leave it where it is.
        Ok(v) if v.schema() > SCHEMA => None,
        Ok(v) => Some(v),
        Err(_) => {
            let _ = std::fs::rename(path, path.with_extension("bad"));
            crate::ui::warn(&format!(
                "{} could not be read and was set aside as .bad",
                path.display()
            ));
            None
        }
    }
}

fn write_atomic<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(value)?;
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    crate::invocation::write_private(&tmp, &json)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

trait HasSchema {
    fn schema(&self) -> u32;
}
impl HasSchema for Desired {
    fn schema(&self) -> u32 {
        self.schema
    }
}
impl HasSchema for Status {
    fn schema(&self) -> u32 {
        self.schema
    }
}

impl Desired {
    pub fn of(
        project: &crate::config::Project,
        destination: &str,
        identity: &str,
        live: bool,
    ) -> Desired {
        let inv = &project.inv;
        Desired {
            schema: SCHEMA,
            live,
            workspace_id: project.workspace_id().to_string(),
            workspace_namespace: project.workspace_namespace().to_string(),
            destination: destination.to_string(),
            identity: identity.to_string(),
            cwd: inv.cwd.to_string_lossy().into_owned(),
            argv_globals: inv.globals_argv(),
            compose_env: inv.compose_env.clone(),
            updated_unix: now_unix(),
        }
    }

    fn rebuild(&self) -> anyhow::Result<Invocation> {
        Invocation::rebuild_in(
            Path::new(&self.cwd),
            &self.argv_globals,
            self.compose_env.clone(),
        )
    }

    pub(crate) fn rebuild_for_stack(&self, found_as: &str) -> anyhow::Result<Rebuilt> {
        let inv = self.rebuild()?;
        let workspace_key = match crate::config::WorkspaceKey::from_namespace(
            &self.workspace_namespace,
            inv.workspace_identity_path(),
        ) {
            Ok(key) => key,
            Err(_) => return Err(invalid_declaration(found_as)),
        };
        if self.workspace_id.is_empty()
            || self.workspace_namespace.is_empty()
            || crate::config::validate_ssh_dest(&self.destination).is_err()
            || self.identity.is_empty()
            || self.stack_id() != found_as
            || workspace_key.id() != self.workspace_id
        {
            return Err(invalid_declaration(found_as));
        }
        Ok(Rebuilt { inv, workspace_key })
    }

    pub(crate) fn project_from_rebuilt(
        &self,
        rebuilt: Rebuilt,
    ) -> anyhow::Result<crate::config::Project> {
        let mut project = crate::config::Project::locate_from_pinned(
            rebuilt.inv,
            rebuilt.workspace_key,
            &self.destination,
        )?;
        project.pin_existing_stack(&self.destination, &self.identity);
        Ok(project)
    }

    pub(crate) fn project_for_stack(
        &self,
        found_as: &str,
    ) -> anyhow::Result<crate::config::Project> {
        self.project_from_rebuilt(self.rebuild_for_stack(found_as)?)
    }

    pub fn stack_id(&self) -> String {
        stack_id(&self.destination, &self.identity)
    }

    // Only `NotFound` counts: `--prune` acts without the server, so "cannot tell" (unreadable,
    // unparsable, relative, or a U+FFFD lossy name) keeps the declaration.
    pub fn gone(&self) -> Option<PathBuf> {
        if recorded_lossily(&self.cwd) {
            return None;
        }
        let cwd = Path::new(&self.cwd);
        if !cwd.is_absolute() {
            return None;
        }
        if not_found(cwd) {
            return Some(cwd.to_path_buf());
        }
        crate::invocation::listed_compose_files(&self.argv_globals)
            .ok()?
            .into_iter()
            .filter(|file| file != "-" && !recorded_lossily(file))
            .map(|file| cwd.join(file))
            .find(|path| not_found(path))
    }
}

fn recorded_lossily(path: &str) -> bool {
    path.contains(char::REPLACEMENT_CHARACTER)
}

fn not_found(path: &Path) -> bool {
    matches!(std::fs::metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

fn invalid_declaration(found_as: &str) -> anyhow::Error {
    crate::ui::fail!(
        "the file that says what to keep alive here does not match its stack or sync workspace"
    )
    .now(format!(
        "declare it again from the project itself: rm -rf {}, then ulak docker compose up -d",
        stack_dir_path(found_as)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| found_as.to_string())
    ))
    .into_err()
}

#[derive(Debug)]
pub(crate) struct Rebuilt {
    pub(crate) inv: Invocation,
    pub(crate) workspace_key: crate::config::WorkspaceKey,
}

pub fn declare(desired: &Desired) -> Option<Desired> {
    let id = desired.stack_id();
    let previous = read_desired(&id);
    let _ = write_desired(&id, desired);
    previous
}

pub fn restore(stack_id: &str, desired: &Desired) {
    let Some(dir) = stack_dir_path(stack_id) else {
        return;
    };
    // A missing declaration was retired under this command; restoring it would resurrect it.
    if dir.join(DESIRED).is_file() {
        restore_in(&dir, desired);
    }
}

fn restore_in(dir: &Path, desired: &Desired) {
    let _ = write_atomic(&dir.join(DESIRED), desired);
}

pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sandbox() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = stack_dir_in(&tmp.path().join("stacks"), "m").unwrap();
        (tmp, dir)
    }

    #[test]
    fn a_nudge_is_taken_exactly_once() {
        let (_tmp, dir) = sandbox();
        assert!(!take_nudge_in(&dir), "no nudge yet, so nothing to take");

        nudge_in(&dir);
        assert!(dir.join(NUDGE).is_file());
        assert!(take_nudge_in(&dir), "the nudge is there and is taken");
        assert!(
            !take_nudge_in(&dir),
            "and it is GONE — otherwise every catalog read would probe again, forever"
        );

        nudge_in(&dir);
        nudge_in(&dir);
        assert!(take_nudge_in(&dir));
        assert!(!take_nudge_in(&dir));
    }

    fn stacks_root() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("stacks");
        std::fs::create_dir_all(&root).unwrap();
        (tmp, root)
    }

    fn declare_in(root: &Path, workspace: &str, destination: &str, identity: &str, live: bool) {
        let desired = Desired {
            schema: SCHEMA,
            live,
            workspace_id: workspace.into(),
            workspace_namespace: "client-a".into(),
            destination: destination.into(),
            identity: identity.into(),
            cwd: "/checkout/a".into(),
            argv_globals: vec!["-f".into(), "a.yaml".into()],
            compose_env: BTreeMap::new(),
            updated_unix: 1,
        };
        let dir = stack_dir_in(root, &desired.stack_id()).unwrap();
        write_atomic(&dir.join(DESIRED), &desired).unwrap();
    }

    #[test]
    fn retiring_a_destination_removes_its_declarations_and_leaves_every_other_one() {
        let (_tmp, root) = stacks_root();
        declare_in(&root, "checkout-a", "dead-server", "api", true);
        declare_in(&root, "checkout-a", "dead-server", "web", false);
        declare_in(&root, "checkout-a", "live-server", "api", true);
        declare_in(&root, "checkout-b", "dead-server", "other", true);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 4);

        let report = retire_declarations_in(&root, "checkout-a", "dead-server");

        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(
            report.stacks,
            vec![
                RetiredStack {
                    identity: "api".into(),
                    destination: "dead-server".into(),
                    cwd: "/checkout/a".into(),
                    live: true
                },
                RetiredStack {
                    identity: "web".into(),
                    destination: "dead-server".into(),
                    cwd: "/checkout/a".into(),
                    live: false
                },
            ],
            "sorted by identity, and the live bit survives into the receipt"
        );
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
        let left = retire_declarations_in(&root, "checkout-a", "live-server");
        assert_eq!(left.stacks.len(), 1, "the live server's declaration stayed");
        let other = retire_declarations_in(&root, "checkout-b", "dead-server");
        assert_eq!(
            other.stacks.len(),
            1,
            "the other checkout's declaration stayed"
        );
    }

    #[test]
    fn retiring_a_declaration_keeps_the_tunnel_pid_record_for_the_orphan_sweep() {
        let (_tmp, root) = stacks_root();
        declare_in(&root, "checkout-a", "dead-server", "api", true);
        let dir = std::fs::read_dir(&root)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::write(dir.join("tunnels.pid"), b"4242\n").unwrap();
        std::fs::write(dir.join(STATUS), b"{}").unwrap();
        std::fs::write(dir.join(NUDGE), b"").unwrap();

        let report = retire_declarations_in(&root, "checkout-a", "dead-server");
        assert_eq!(report.stacks.len(), 1);
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert!(!dir.join(DESIRED).exists(), "the declaration is gone");
        assert!(!dir.join(STATUS).exists() && !dir.join(NUDGE).exists());
        assert_eq!(
            std::fs::read(dir.join("tunnels.pid")).unwrap(),
            b"4242\n",
            "the pid record survives for forward::sweep_orphans"
        );
        assert!(
            read::<Desired>(&dir.join(DESIRED)).is_none(),
            "and the leftover directory is no declaration"
        );
    }

    #[test]
    fn a_destination_that_matches_nothing_retires_nothing() {
        let (_tmp, root) = stacks_root();
        declare_in(&root, "checkout-a", "dead-server", "api", true);

        let report = retire_declarations_in(&root, "checkout-a", "dead-server ");
        assert!(
            report.stacks.is_empty(),
            "a trailing space is a different host"
        );
        assert!(report.failures.is_empty());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    }

    #[test]
    fn litter_in_the_stacks_root_is_neither_retired_nor_a_failure() {
        let (_tmp, root) = stacks_root();
        declare_in(&root, "checkout-a", "dead-server", "api", true);
        std::fs::write(root.join("not-a-directory"), b"x").unwrap();
        std::fs::create_dir(root.join("no-desired-inside")).unwrap();

        let report = retire_declarations_in(&root, "checkout-a", "dead-server");
        assert_eq!(report.stacks.len(), 1);
        assert!(report.failures.is_empty());
        assert!(root.join("not-a-directory").is_file());
        assert!(root.join("no-desired-inside").is_dir());

        let missing = retire_declarations_in(&root.join("never-made"), "checkout-a", "dead-server");
        assert_eq!(missing, Retired::default());
    }

    fn declare_from(
        root: &Path,
        workspace: &str,
        destination: &str,
        identity: &str,
        cwd: &Path,
        files: &[&Path],
    ) -> (String, Desired) {
        let mut argv_globals = Vec::new();
        for file in files {
            argv_globals.push("-f".to_string());
            argv_globals.push(file.display().to_string());
        }
        argv_globals.push("--project-directory".into());
        argv_globals.push(cwd.display().to_string());
        let desired = Desired {
            schema: SCHEMA,
            live: true,
            workspace_id: workspace.into(),
            workspace_namespace: "client-a".into(),
            destination: destination.into(),
            identity: identity.into(),
            cwd: cwd.display().to_string(),
            argv_globals,
            compose_env: BTreeMap::new(),
            updated_unix: 1,
        };
        let id = desired.stack_id();
        let dir = stack_dir_in(root, &id).unwrap();
        write_atomic(&dir.join(DESIRED), &desired).unwrap();
        (id, desired)
    }

    fn files_under(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut out = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    out.push((path.clone(), std::fs::read(&path).unwrap()));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn a_machine_wide_retirement_takes_one_server_from_every_checkout_and_nothing_else() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("stacks");
        let receipts = tmp.path().join("workspaces/aaaa/destinations/d1");
        std::fs::create_dir_all(&receipts).unwrap();
        std::fs::write(receipts.join("ledger"), b"src/\nsrc/main.rs\n").unwrap();
        std::fs::write(receipts.join("synced"), b"1").unwrap();
        let before = files_under(&tmp.path().join("workspaces"));

        let one = tmp.path().join("one");
        let two = tmp.path().join("two");
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        let deleted = tmp.path().join("worktree-removed");
        declare_from(&root, "aaaa", "dead-box", "one", &one, &[]);
        declare_from(&root, "bbbb", "dead-box", "two", &two, &[]);
        declare_from(&root, "cccc", "dead-box", "wt", &deleted, &[]);
        declare_from(&root, "aaaa", "other-box", "one", &one, &[]);

        let report = retire_where_in(&root, |_, d| d.destination == "dead-box");

        assert!(report.failures.is_empty(), "{:?}", report.failures);
        let retired: Vec<(&str, &str)> = report
            .stacks
            .iter()
            .map(|s| (s.identity.as_str(), s.destination.as_str()))
            .collect();
        assert_eq!(
            retired,
            [("one", "dead-box"), ("two", "dead-box"), ("wt", "dead-box")],
            "every checkout's declaration on that server, the deleted one too"
        );
        let left: Vec<String> = retire_where_in(&root, |_, _| false)
            .stacks
            .into_iter()
            .map(|s| s.identity)
            .collect();
        assert!(left.is_empty(), "a refusing selector retires nothing");
        let mut remaining: Vec<Desired> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .filter_map(|e| read::<Desired>(&e.path().join(DESIRED)))
            .collect();
        assert_eq!(remaining.len(), 1, "only the other server's declaration");
        let survivor = remaining.pop().unwrap();
        assert_eq!(
            (survivor.identity.as_str(), survivor.destination.as_str()),
            ("one", "other-box")
        );
        assert_eq!(
            files_under(&tmp.path().join("workspaces")),
            before,
            "receipts and ledger survive a retirement byte for byte"
        );
    }

    #[test]
    fn a_retirement_by_stack_id_takes_only_the_unchanged_declarations_it_was_given() {
        let (_tmp, root) = stacks_root();
        let gone = root.parent().unwrap().join("gone");
        let (dead_id, dead) = declare_from(&root, "aaaa", "box", "dead", &gone, &[]);
        let (_, shared) = declare_from(&root, "aaaa", "box", "same-workspace", &gone, &[]);
        let agreed: BTreeMap<String, Desired> = [(dead_id.clone(), dead)].into();

        let mut changed = shared.clone();
        changed.updated_unix = 2;
        let report = retire_where_in(&root, |id, d| agreed.get(id) == Some(d));
        assert_eq!(report.stacks.len(), 1);
        assert_eq!(report.stacks[0].identity, "dead");
        assert!(read::<Desired>(&stack_dir_path_in(&root, &shared.stack_id())).is_some());

        let rewritten = stack_dir_in(&root, &shared.stack_id()).unwrap();
        write_atomic(&rewritten.join(DESIRED), &changed).unwrap();
        let stale: BTreeMap<String, Desired> = [(shared.stack_id(), shared)].into();
        let report = retire_where_in(&root, |id, d| stale.get(id) == Some(d));
        assert!(report.stacks.is_empty(), "{:?}", report.stacks);
        assert!(rewritten.join(DESIRED).is_file());
    }

    fn stack_dir_path_in(root: &Path, id: &str) -> PathBuf {
        root.join(id).join(DESIRED)
    }

    #[test]
    fn a_checkout_is_gone_only_when_its_directory_or_a_compose_file_is_not_found() {
        let (tmp, root) = stacks_root();
        let here = tmp.path().join("here");
        std::fs::create_dir_all(&here).unwrap();
        let compose = here.join("compose.yaml");
        std::fs::write(&compose, "services: {}\n").unwrap();

        let (_, alive) = declare_from(&root, "aaaa", "box", "alive", &here, &[&compose]);
        assert_eq!(alive.gone(), None);

        let renamed = here.join("compose.dev.yaml");
        let (_, file_gone) = declare_from(&root, "aaaa", "box", "renamed", &here, &[&renamed]);
        assert_eq!(file_gone.gone(), Some(renamed));

        let worktree = tmp.path().join("removed-worktree");
        let (_, dir_gone) = declare_from(
            &root,
            "aaaa",
            "box",
            "wt",
            &worktree,
            &[&worktree.join("compose.yaml")],
        );
        assert_eq!(
            dir_gone.gone(),
            Some(worktree),
            "the directory is named first"
        );

        let mut relative = alive.clone();
        relative.argv_globals = vec!["-f".into(), "missing.yaml".into()];
        assert_eq!(relative.gone(), Some(here.join("missing.yaml")));

        let mut unparsable = alive.clone();
        unparsable.argv_globals = vec!["-f".into()];
        assert_eq!(unparsable.gone(), None, "an argv that does not parse");
        let mut relative_cwd = alive.clone();
        relative_cwd.cwd = "not/absolute".into();
        assert_eq!(relative_cwd.gone(), None, "a cwd that is not absolute");
        let mut through_a_file = alive.clone();
        through_a_file.cwd = compose.join("inside").display().to_string();
        assert_eq!(
            through_a_file.gone(),
            None,
            "a parent that is a file is not NotFound"
        );
    }

    #[test]
    fn a_path_recorded_with_a_replacement_character_is_never_called_gone() {
        let (tmp, root) = stacks_root();
        let here = tmp.path().join("here");
        std::fs::create_dir_all(&here).unwrap();
        let compose = here.join("compose.yaml");
        std::fs::write(&compose, "services: {}\n").unwrap();
        let (_, alive) = declare_from(&root, "aaaa", "box", "alive", &here, &[&compose]);

        let mut lossy_cwd = alive.clone();
        lossy_cwd.cwd = tmp.path().join("caf\u{FFFD}").display().to_string();
        assert!(
            not_found(Path::new(&lossy_cwd.cwd)),
            "the fixture is absent"
        );
        assert_eq!(lossy_cwd.gone(), None, "a cwd that was not UTF-8");

        let mut lossy_file = alive.clone();
        lossy_file.argv_globals = vec!["-f".into(), "compose.caf\u{FFFD}.yaml".into()];
        assert_eq!(lossy_file.gone(), None, "a -f file that was not UTF-8");

        let mut beside_a_missing_one = alive.clone();
        beside_a_missing_one.argv_globals = vec![
            "-f".into(),
            "compose.caf\u{FFFD}.yaml".into(),
            "-f".into(),
            "missing.yaml".into(),
        ];
        assert_eq!(
            beside_a_missing_one.gone(),
            Some(here.join("missing.yaml")),
            "a readable name that is missing still counts"
        );
    }

    fn declaration_for(project_dir: &Path, destination: &str) -> Desired {
        std::fs::write(project_dir.join("compose.yaml"), "services: {}\n").unwrap();
        let inv = Invocation::capture_in(project_dir, &[], BTreeMap::new()).unwrap();
        let project = crate::config::Project {
            config_home: project_dir.to_path_buf(),
            anchor: project_dir.to_path_buf(),
            name: "stack".into(),
            identity: "api".into(),
            stack_pin: None,
            config: crate::config::Config::default(),
            workspace_key: crate::config::WorkspaceKey::from_namespace(
                "test-client",
                inv.workspace_identity_path(),
            )
            .unwrap(),
            inv,
        };
        Desired::of(&project, destination, "api", true)
    }

    #[test]
    fn a_declaration_whose_destination_could_never_reach_ssh_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().canonicalize().unwrap();

        let fine = declaration_for(&project, "deploy@my-server");
        fine.rebuild_for_stack(&fine.stack_id())
            .expect("an ordinary destination rebuilds");

        let hostile = declaration_for(&project, "-oProxyCommand=touch /tmp/pwned");
        let err = hostile
            .rebuild_for_stack(&hostile.stack_id())
            .expect_err("a destination beginning with - must never reach OpenSSH");
        let said = crate::ui::flatten(&err);
        assert!(
            said.contains("does not match its stack or sync workspace"),
            "{said}"
        );
    }

    #[test]
    fn a_rollback_never_resurrects_a_declaration_that_was_retired_underneath_it() {
        let previous = Desired {
            schema: SCHEMA,
            live: true,
            workspace_id: "checkout-a".into(),
            workspace_namespace: "client-a".into(),
            destination: "server".into(),
            identity: "api".into(),
            cwd: "/checkout/a".into(),
            argv_globals: vec!["-f".into(), "a.yaml".into()],
            compose_env: BTreeMap::new(),
            updated_unix: 1,
        };
        let id = format!("rollback-{}", std::process::id());
        let mut attempted = previous.clone();
        attempted.live = false;
        write_desired(&id, &attempted).unwrap();

        restore(&id, &previous);
        assert!(
            read_desired(&id).is_some_and(|d| d.live),
            "a declaration still on disk is put back whole"
        );

        std::fs::remove_dir_all(stack_dir_path(&id).unwrap()).unwrap();
        restore(&id, &previous);
        assert!(
            read_desired(&id).is_none() && !stack_dir_path(&id).unwrap().exists(),
            "a retired declaration stays retired, and its directory is not recreated"
        );
    }

    #[test]
    fn rollback_restores_the_whole_previous_stack_declaration() {
        let (_tmp, dir) = sandbox();
        let old = Desired {
            schema: SCHEMA,
            live: true,
            workspace_id: "checkout-a".into(),
            workspace_namespace: "client-a".into(),
            destination: "server".into(),
            identity: "api".into(),
            cwd: "/checkout/a".into(),
            argv_globals: vec!["-f".into(), "a.yaml".into()],
            compose_env: BTreeMap::new(),
            updated_unix: 1,
        };
        let new = Desired {
            workspace_id: "checkout-b".into(),
            cwd: "/checkout/b".into(),
            argv_globals: vec!["-f".into(), "b.yaml".into()],
            updated_unix: 2,
            ..old.clone()
        };
        let path = dir.join(DESIRED);
        write_atomic(&path, &old).unwrap();

        let previous: Desired = read(&path).unwrap();
        write_atomic(&path, &new).unwrap();
        restore_in(&dir, &previous);
        assert_eq!(read::<Desired>(&path), Some(old));
    }

    #[test]
    fn a_corrupt_file_is_set_aside_and_the_reader_survives() {
        let (_tmp, dir) = sandbox();
        let path = dir.join(DESIRED);
        std::fs::write(&path, b"{\"schema\": 1, \"cwd\"").unwrap();

        assert!(
            read::<Desired>(&path).is_none(),
            "a corrupt file must read as absent"
        );
        assert!(
            dir.join("desired.bad").is_file(),
            "the evidence must be kept, not deleted"
        );
        assert!(
            !path.is_file(),
            "the corpse must not stay in the way of the next write"
        );
    }

    #[test]
    fn a_file_from_a_newer_ulak_is_left_alone() {
        let (_tmp, dir) = sandbox();
        let path = dir.join(DESIRED);
        std::fs::write(&path, br#"{"schema": 99, "cwd": "/x", "live": true}"#).unwrap();

        assert!(read::<Desired>(&path).is_none());
        assert!(
            path.is_file(),
            "a newer file must be left exactly where it is"
        );
    }

    #[test]
    fn unknown_fields_do_not_break_an_older_reader() {
        let (_tmp, dir) = sandbox();
        let path = dir.join(DESIRED);
        std::fs::write(
            &path,
            br#"{"schema": 2, "cwd": "/x", "live": true, "invented_later": [1,2,3]}"#,
        )
        .unwrap();

        let d: Desired = read(&path).expect("a field we do not know must be ignored");
        assert!(d.live);
        assert_eq!(d.cwd, "/x");
    }

    #[test]
    fn files_are_private_and_land_whole() {
        let (_tmp, dir) = sandbox();
        let path = dir.join(DESIRED);
        let d = Desired {
            schema: SCHEMA,
            live: true,
            workspace_id: "w".into(),
            workspace_namespace: "client-a".into(),
            destination: "server".into(),
            identity: "demo".into(),
            cwd: "/x".into(),
            argv_globals: vec!["-f".into(), "a.yaml".into()],
            compose_env: BTreeMap::new(),
            updated_unix: 7,
        };
        write_atomic(&path, &d).unwrap();

        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600,
            "the intent names the user's paths — it is nobody else's business"
        );
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "rename left a temp behind: {leftovers:?}"
        );

        let back: Desired = read(&path).unwrap();
        assert!(back.live);
        assert_eq!(back.argv_globals, vec!["-f", "a.yaml"]);
    }

    #[test]
    fn an_invocation_survives_the_round_trip_intact() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let proj = root.join("stack");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("compose.base.yaml"), "services: {}\n").unwrap();
        std::fs::write(root.join("shared.env"), "K=V\n").unwrap();

        let argv: Vec<String> = [
            "-f",
            "compose.base.yaml",
            "-p",
            "demo",
            "--profile",
            "dev",
            "--env-file",
            "../shared.env",
            "up",
            "-d",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let mut env = BTreeMap::new();
        env.insert("COMPOSE_BAKE".to_string(), "true".to_string());
        let original = Invocation::capture_in(&proj, &argv, env).unwrap();
        let project = crate::config::Project {
            config_home: proj.clone(),
            anchor: proj.clone(),
            name: "stack".into(),
            identity: "demo".into(),
            stack_pin: None,
            config: crate::config::Config::default(),
            workspace_key: crate::config::WorkspaceKey::from_namespace(
                "test-client",
                original.workspace_identity_path(),
            )
            .unwrap(),
            inv: original.clone(),
        };

        let path = stack_dir_in(&root.join("stacks"), "m")
            .unwrap()
            .join(DESIRED);
        let stored = Desired::of(&project, "my-server", "demo", true);
        write_atomic(&path, &stored).unwrap();
        let rebuilt: Desired = read(&path).unwrap();
        assert!(rebuilt.live);
        let inv = rebuilt.rebuild().unwrap();

        assert_eq!(inv.cwd, original.cwd);
        assert_eq!(inv.compose_files, original.compose_files);
        assert_eq!(inv.project_dir, original.project_dir);
        assert_eq!(inv.project_name, original.project_name);
        assert_eq!(inv.env_files, original.env_files);
        assert_eq!(inv.profiles, original.profiles);
        assert_eq!(inv.compose_env, original.compose_env);
        assert_eq!(
            inv.workspace_identity_path(),
            original.workspace_identity_path()
        );
        assert_eq!(inv.compose_identity(), original.compose_identity());
        assert_eq!(rebuilt.workspace_id, project.workspace_id());
        assert_eq!(rebuilt.workspace_namespace, "test-client");
        assert_eq!(rebuilt.destination, "my-server");
        assert_eq!(rebuilt.identity, "demo");
        assert!(rebuilt.rebuild_for_stack(&rebuilt.stack_id()).is_ok());
        assert!(
            rebuilt.rebuild_for_stack("a-different-stack-id").is_err(),
            "moving an intent file must not redirect a service holding SSH keys"
        );
        let mut unsafe_namespace = rebuilt.clone();
        unsafe_namespace.workspace_namespace = "../elsewhere".into();
        let err = unsafe_namespace
            .rebuild_for_stack(&unsafe_namespace.stack_id())
            .unwrap_err();
        assert!(
            err.to_string().contains("does not match"),
            "an unsafe path segment must be treated as a corrupt declaration: {err}"
        );
        assert!(
            inv.args.is_empty(),
            "the file must not carry a command to run"
        );
    }

    #[test]
    fn stack_ids_follow_dockers_daemon_and_project_namespace() {
        assert_ne!(stack_id("server", "a"), stack_id("server", "b"));
        assert_ne!(stack_id("server-a", "demo"), stack_id("server-b", "demo"));
        assert_eq!(stack_id("server", "demo"), stack_id("server", "demo"));
    }

    #[test]
    fn the_service_half_of_the_contract_round_trips_too() {
        let (_tmp, dir) = sandbox();
        let path = dir.join(STATUS);
        let st = Status {
            schema: SCHEMA,
            updated_unix: 100,
            connection: "up".into(),
            since_unix: 90,
            tunnels: vec![
                TunnelState {
                    port: 8080,
                    service: "web".into(),
                    open: true,
                    service_running: Some(true),
                    remote_port: None,
                },
                TunnelState {
                    port: 15432,
                    service: "db".into(),
                    open: false,
                    service_running: Some(false),
                    remote_port: Some(5432),
                },
            ],
            last_sync_unix: 99,
            pulled_total: 3,
            note: Some("5432 is taken on this machine".into()),
            conflicts: vec!["src/a.rs".into(), "src/b.rs".into()],
            reverse: vec![ReverseState {
                remote_port: 19003,
                local_port: 9003,
                open: false,
            }],
        };
        write_atomic(&path, &st).unwrap();

        let back: Status = read(&path).unwrap();
        assert_eq!(back.connection, "up");
        assert_eq!(back.tunnels.len(), 2);
        assert!(!back.tunnels[1].open);
        assert_eq!(back.tunnels[0].service_running, Some(true));
        assert_eq!(back.tunnels[1].service_running, Some(false));
        assert_eq!(back.tunnels[0].remote_port, None);
        assert_eq!(back.tunnels[1].remote_port, Some(5432));
        assert_eq!(back.pulled_total, 3);
        assert_eq!(back.note.as_deref(), Some("5432 is taken on this machine"));
        assert_eq!(back.conflicts, ["src/a.rs", "src/b.rs"]);
        assert_eq!(
            back.reverse,
            [ReverseState {
                remote_port: 19003,
                local_port: 9003,
                open: false
            }]
        );
    }

    #[test]
    fn reverse_tunnels_are_written_only_when_there_are_some() {
        let st = Status {
            schema: SCHEMA,
            ..Status::default()
        };
        let json = serde_json::to_string(&st).unwrap();
        assert!(!json.contains("reverse"), "{json}");
        let back: Status = serde_json::from_str(r#"{"schema": 3}"#).unwrap();
        assert!(back.reverse.is_empty());
        assert_eq!(SCHEMA, 3, "a new defaulted field never moves SCHEMA");

        assert_eq!(forward_target("db", None), "db");
        assert_eq!(forward_target("db", Some(5432)), "db:5432");
        assert_eq!(forward_target("", Some(8080)), "server:8080");
    }

    #[test]
    fn a_status_without_the_conflict_list_reads_as_no_conflicts() {
        let (_tmp, dir) = sandbox();
        let path = dir.join(STATUS);
        std::fs::write(
            &path,
            format!(r#"{{"schema": {SCHEMA}, "connection": "up", "note": "x"}}"#),
        )
        .unwrap();
        let st: Status = read(&path).expect("an older writer's file must parse");
        assert!(st.conflicts.is_empty());
        assert_eq!(st.note.as_deref(), Some("x"));
    }

    #[test]
    fn a_tunnel_report_without_the_liveness_field_reads_as_unknown() {
        let (_tmp, dir) = sandbox();
        let path = dir.join(STATUS);
        std::fs::write(
            &path,
            br#"{"schema": 3, "tunnels": [{"port": 8080, "service": "web", "open": true}]}"#,
        )
        .unwrap();
        let st: Status = read(&path).expect("an older writer's file must parse");
        assert_eq!(st.tunnels[0].service_running, None);
        assert_eq!(
            st.tunnels[0].remote_port, None,
            "an older writer's tunnel is a plain one"
        );
    }

    #[test]
    fn only_a_remapped_tunnel_writes_its_server_port() {
        let plain = TunnelState {
            port: 8080,
            service: "web".into(),
            open: true,
            service_running: Some(true),
            remote_port: None,
        };
        assert_eq!(
            serde_json::to_string(&plain).unwrap(),
            r#"{"port":8080,"service":"web","open":true,"service_running":true}"#
        );
        let remapped = TunnelState {
            port: 15432,
            remote_port: Some(5432),
            ..plain
        };
        let json = serde_json::to_string(&remapped).unwrap();
        assert!(json.ends_with(r#","remote_port":5432}"#), "{json}");
        assert_eq!(SCHEMA, 3, "a new defaulted field never moves SCHEMA");
    }
}
