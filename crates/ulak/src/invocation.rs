//! The canonical invocation, built once per command with Docker's own file and project-name rules.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::docker_project_name;
use crate::ui::fail;
use anyhow::{Context, Result};

const STANDARD_FILES: &[&str] = &[
    "compose.yaml",
    "compose.yml",
    "docker-compose.yaml",
    "docker-compose.yml",
];

const OWNED_VALUE_FLAGS: &[&str] = &[
    "-f",
    "--file",
    "-p",
    "--project-name",
    "--profile",
    "--env-file",
    "--project-directory",
];

const PASSTHRU_VALUE_FLAGS: &[&str] = &["--ansi", "--log-level", "--parallel", "--progress"];

const PASSTHRU_BOOL_FLAGS: &[&str] = &["--compatibility", "--dry-run", "--all-resources"];

const OWNED_COMPOSE_ENV: &[&str] = &[
    "COMPOSE_FILE",
    "COMPOSE_PATH_SEPARATOR",
    "COMPOSE_PROJECT_NAME",
    "COMPOSE_PROJECT_DIR",
    "COMPOSE_ENV_FILE",
    "COMPOSE_ENV_FILES",
    "COMPOSE_PROFILES",
];

pub(crate) fn compose_environment_is_explicit() -> bool {
    any_owned_compose_environment(|name| {
        std::env::var_os(name).is_some_and(|value| !value.is_empty())
    })
}

fn any_owned_compose_environment(mut has_value: impl FnMut(&str) -> bool) -> bool {
    OWNED_COMPOSE_ENV.iter().any(|name| has_value(name))
}

#[derive(Debug, Clone)]
pub struct Invocation {
    pub cwd: PathBuf,
    pub compose_files: Vec<PathBuf>,
    pub project_dir: PathBuf,
    pub project_name: Option<String>,
    pub env_files: Vec<PathBuf>,
    pub profiles: Vec<String>,
    pub compose_env: BTreeMap<String, String>,
    pub args: Vec<String>,
    pub subcommand: Option<String>,
    pub subcommand_at: Option<usize>,
}

impl Invocation {
    pub fn workspace(cwd: PathBuf, project_dir: PathBuf) -> Invocation {
        Invocation {
            cwd,
            compose_files: Vec::new(),
            project_dir,
            project_name: None,
            env_files: Vec::new(),
            profiles: Vec::new(),
            compose_env: BTreeMap::new(),
            args: Vec::new(),
            subcommand: None,
            subcommand_at: None,
        }
    }

    pub fn capture(argv: &[String]) -> Result<Invocation> {
        let cwd = std::env::current_dir().context("cannot read current directory")?;
        Self::capture_in(&cwd, argv, std::env::vars().collect())
    }

    pub fn capture_in(
        cwd: &Path,
        argv: &[String],
        env: BTreeMap<String, String>,
    ) -> Result<Invocation> {
        Self::build(cwd, argv, env)
    }

    /// `desired.json` enters here as untrusted input and gets exactly the checks a typed `-f` gets.
    pub fn rebuild_in(
        cwd: &Path,
        argv: &[String],
        env: BTreeMap<String, String>,
    ) -> Result<Invocation> {
        Self::build(cwd, argv, env)
    }

    fn build(cwd: &Path, argv: &[String], env: BTreeMap<String, String>) -> Result<Invocation> {
        let cwd = cwd
            .canonicalize()
            .with_context(|| format!("cannot canonicalize {}", cwd.display()))?;
        let split = split_globals(argv)?;

        let project_name = split
            .project_name
            .or_else(|| env.get("COMPOSE_PROJECT_NAME").cloned())
            .filter(|n| !n.is_empty());
        let mut profiles = split.profiles;
        if profiles.is_empty()
            && let Some(p) = env.get("COMPOSE_PROFILES")
        {
            profiles = p
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
        }
        let env_files: Vec<PathBuf> = split
            .env_files
            .iter()
            .map(|f| absolutize(&cwd, f))
            .collect();
        let project_directory = split.project_directory.map(|d| absolutize(&cwd, &d));

        let compose_files = if !split.files.is_empty() {
            resolve_listed(&cwd, &split.files, "-f")?
        } else if let Some(list) = env.get("COMPOSE_FILE").filter(|v| !v.is_empty()) {
            let sep = env
                .get("COMPOSE_PATH_SEPARATOR")
                .filter(|s| !s.is_empty())
                .map(String::as_str)
                .unwrap_or(":");
            let parts: Vec<String> = list.split(sep).map(str::to_string).collect();
            resolve_listed(&cwd, &parts, "COMPOSE_FILE")?
        } else {
            discover(&cwd)?
        };

        // Never feed `Desired` in here: that would be a hidden sixth Docker precedence rung.
        let project_dir = match project_directory {
            Some(d) => d,
            None => compose_files[0]
                .parent()
                .unwrap_or(Path::new("/"))
                .to_path_buf(),
        };

        let compose_env = env
            .into_iter()
            .filter(|(k, _)| {
                k.starts_with("COMPOSE_")
                    && !OWNED_COMPOSE_ENV.contains(&k.as_str())
                    && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            })
            .collect();

        let inv = Invocation {
            cwd,
            compose_files,
            project_dir,
            project_name,
            env_files,
            profiles,
            compose_env,
            args: split.rest,
            subcommand: split.subcommand,
            subcommand_at: split.subcommand_at,
        };
        Ok(inv)
    }

    pub fn globals_argv(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut push = |flag: &str, value: String| {
            out.push(flag.to_string());
            out.push(value);
        };
        for f in &self.compose_files {
            push("-f", f.to_string_lossy().into_owned());
        }
        if let Some(p) = &self.project_name {
            push("-p", p.clone());
        }
        for p in &self.profiles {
            push("--profile", p.clone());
        }
        for e in &self.env_files {
            push("--env-file", e.to_string_lossy().into_owned());
        }
        // Always pinned, or a rebuild could re-derive a different project directory.
        push(
            "--project-directory",
            self.project_dir.to_string_lossy().into_owned(),
        );
        out
    }

    pub fn flags_line(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        for f in &self.compose_files {
            parts.push(format!("-f {}", short(&self.cwd, f)));
        }
        if let Some(p) = &self.project_name {
            parts.push(format!("-p {p}"));
        }
        for p in &self.profiles {
            parts.push(format!("--profile {p}"));
        }
        for e in &self.env_files {
            parts.push(format!("--env-file {}", short(&self.cwd, e)));
        }
        parts.join(" ")
    }

    pub fn base_anchor(&self) -> PathBuf {
        let mut paths: Vec<&Path> = vec![&self.project_dir];
        paths.extend(self.compose_files.iter().filter_map(|f| f.parent()));
        paths.extend(self.env_files.iter().filter_map(|f| f.parent()));
        common_ancestor(&paths)
    }

    pub fn default_name(&self) -> String {
        docker_project_name(
            self.project_dir
                .file_name()
                .map(|s| s.to_string_lossy())
                .unwrap_or_default()
                .as_ref(),
        )
    }

    pub(crate) fn workspace_identity_path(&self) -> &Path {
        self.compose_files
            .first()
            .map(PathBuf::as_path)
            .unwrap_or(&self.project_dir)
    }

    pub fn compose_identity(&self) -> String {
        match &self.project_name {
            Some(name) => name.clone(),
            None => self.default_name(),
        }
    }
}

pub fn common_ancestor(dirs: &[&Path]) -> PathBuf {
    let Some((first, rest)) = dirs.split_first() else {
        return PathBuf::from("/");
    };
    let mut common: Vec<_> = first.components().collect();
    for d in rest {
        let other: Vec<_> = d.components().collect();
        let keep = common
            .iter()
            .zip(&other)
            .take_while(|(a, b)| a == b)
            .count();
        common.truncate(keep);
    }
    common.iter().collect()
}

pub fn anchor_rel(anchor: &Path, p: &Path) -> Option<String> {
    let rel = p.strip_prefix(anchor).ok()?;
    if rel.as_os_str().is_empty() {
        return Some(".".into());
    }
    Some(rel.to_string_lossy().into_owned())
}

fn short(cwd: &Path, p: &Path) -> String {
    p.strip_prefix(cwd)
        .unwrap_or(p)
        .to_string_lossy()
        .into_owned()
}

fn absolutize(cwd: &Path, raw: &str) -> PathBuf {
    let p = PathBuf::from(raw);
    let joined = if p.is_absolute() { p } else { cwd.join(p) };
    joined.canonicalize().unwrap_or(joined)
}

fn resolve_listed(cwd: &Path, list: &[String], origin: &str) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for raw in list {
        if raw == "-" {
            return Err(fail!("Ulak cannot read a compose file from stdin (`-f -`)")
                .now("write it to a file and pass that path instead")
                .into_err());
        }
        let path = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            cwd.join(raw)
        };
        let path = path.canonicalize().map_err(|e| {
            fail!("compose file {raw} (from {origin}) cannot be read: {e}")
                .now(format!("check the path from {}", cwd.display()))
                .into_err()
        })?;
        if !path.is_file() {
            return Err(fail!("{} is not a file", path.display())
                .now("point -f at a compose YAML file")
                .into_err());
        }
        out.push(path);
    }
    if out.is_empty() {
        return Err(fail!("no compose file given in {origin}")
            .now("pass one: ulak docker compose -f compose.yaml <command>")
            .into_err());
    }
    Ok(out)
}

fn discover(cwd: &Path) -> Result<Vec<PathBuf>> {
    for dir in cwd.ancestors() {
        let Some(name) = STANDARD_FILES.iter().find(|f| dir.join(f).is_file()) else {
            continue;
        };
        let mut files = vec![dir.join(name)];
        let (stem, ext) = name.rsplit_once('.').unwrap_or((name, "yaml"));
        for over_ext in [ext, if ext == "yaml" { "yml" } else { "yaml" }] {
            let over = dir.join(format!("{stem}.override.{over_ext}"));
            if over.is_file() {
                files.push(over);
                break;
            }
        }
        return Ok(files);
    }
    Err(fail!("{NO_PROJECT} {} or any parent directory", cwd.display())
        .now("cd into your compose project, or name the files: ulak docker compose -f a.yaml -f b.yaml <command>")
        .into_err())
}

pub(crate) fn listed_compose_files(argv: &[String]) -> Result<Vec<String>> {
    Ok(split_globals(argv)?.files)
}

#[derive(Debug, Default)]
struct Split {
    files: Vec<String>,
    project_name: Option<String>,
    profiles: Vec<String>,
    env_files: Vec<String>,
    project_directory: Option<String>,
    rest: Vec<String>,
    subcommand: Option<String>,
    subcommand_at: Option<usize>,
}

/// pflag spells `-papi` and `-p=api`; an empty value stays `None` so the stray check rejects it.
fn attached_owned_short(arg: &str) -> Option<(&'static str, String)> {
    let flag = OWNED_VALUE_FLAGS
        .iter()
        .copied()
        .find(|f| f.len() == 2 && arg.len() > 2 && arg.starts_with(f))?;
    let rest = &arg[2..];
    let value = rest.strip_prefix('=').unwrap_or(rest);
    (!value.is_empty()).then(|| (flag, value.to_string()))
}

fn split_globals(argv: &[String]) -> Result<Split> {
    let mut s = Split::default();
    let mut i = 0;
    while i < argv.len() {
        let arg = &argv[i];
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => match attached_owned_short(arg) {
                Some((f, v)) => (f, Some(v)),
                None => (arg.as_str(), None),
            },
        };

        if OWNED_VALUE_FLAGS.contains(&flag) {
            let value = match inline {
                Some(v) => v,
                None => {
                    i += 1;
                    argv.get(i).cloned().ok_or_else(|| {
                        fail!("{flag} needs a value")
                            .now(format!("e.g. {flag} <value>"))
                            .into_err()
                    })?
                }
            };
            match flag {
                "-f" | "--file" => {
                    s.files.push(value);
                }
                "-p" | "--project-name" => {
                    s.project_name = Some(value);
                }
                "--profile" => s.profiles.push(value),
                "--env-file" => s.env_files.push(value),
                "--project-directory" => s.project_directory = Some(value),
                _ => unreachable!("OWNED_VALUE_FLAGS is exhaustive"),
            }
            i += 1;
            continue;
        }

        if PASSTHRU_BOOL_FLAGS.contains(&flag) {
            s.rest.push(arg.clone());
            i += 1;
            continue;
        }
        if PASSTHRU_VALUE_FLAGS.contains(&flag) {
            s.rest.push(arg.clone());
            i += 1;
            if inline.is_none()
                && let Some(v) = argv.get(i)
            {
                s.rest.push(v.clone());
                i += 1;
            }
            continue;
        }
        break;
    }

    // Record `subcommand_at` from this scan: `rest` opens with passthrough globals, and their
    // values are bare words too.
    let globals_len = s.rest.len();
    let at = argv[i..].iter().position(|a| !a.starts_with('-'));
    s.subcommand = at.map(|p| argv[i + p].clone());
    s.subcommand_at = at.map(|p| globals_len + p);
    s.rest.extend_from_slice(&argv[i..]);

    // Only the region before the subcommand: `exec -T db psql -p 5432` carries a container flag.
    let head_len = s
        .rest
        .iter()
        .position(|a| Some(a.as_str()) == s.subcommand.as_deref())
        .unwrap_or(s.rest.len());
    if let Some(stray) = s.rest[..head_len].iter().find(|a| {
        let f = a.split('=').next().unwrap_or(a);
        OWNED_VALUE_FLAGS.contains(&f) || attached_owned_short(a).is_some()
    }) {
        return Err(fail!(
            "the compose global {stray} came after a flag Ulak does not know, so it could not be captured"
        )
        .now(format!("put {stray} first: ulak docker compose {stray} … <command>"))
        .into_err());
    }
    Ok(s)
}

pub const NO_PROJECT: &str = "no compose file found in";

pub fn state_dir() -> Option<PathBuf> {
    // A unit test must never reach the developer's real state.
    if cfg!(test) {
        return Some(std::env::temp_dir().join(format!("ulak-unit-{}", std::process::id())));
    }
    let base = match std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        Some(x) => PathBuf::from(x),
        None => crate::config::home_dir().ok()?.join(".local/state"),
    };
    Some(base.join("ulak"))
}

pub fn state_dir_required() -> Result<PathBuf> {
    state_dir().ok_or_else(|| {
        fail!("HOME is not set, so ulak has nowhere to keep its state")
            .now("export HOME to your home directory and retry")
            .into_err()
    })
}

pub fn private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    let mut perms = std::fs::metadata(dir)?.permissions();
    if perms.mode() & 0o077 != 0 {
        perms.set_mode(0o700);
        std::fs::set_permissions(dir, perms)?;
    }
    Ok(())
}

/// `OpenOptions::mode` applies only on create, so an existing file's mode is set again.
pub fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    f.write_all(bytes)
}

// Sync receipts are per destination: reusing one would skip another server's required first sync.

fn receipt_marker(key: &crate::config::WorkspaceStateKey, name: &str) -> Option<PathBuf> {
    Some(crate::intent::workspace_state_dir_path(key)?.join(name))
}

fn writable_receipt_marker(key: &crate::config::WorkspaceStateKey, name: &str) -> Option<PathBuf> {
    Some(crate::intent::workspace_state_dir(key)?.join(name))
}

pub(crate) fn mark_synced(key: &crate::config::WorkspaceStateKey) {
    if let Some(path) = writable_receipt_marker(key, crate::intent::SYNCED) {
        let _ = write_private(&path, b"");
    }
}

pub(crate) fn ever_synced(key: &crate::config::WorkspaceStateKey) -> bool {
    receipt_marker(key, crate::intent::SYNCED).is_some_and(|p| p.exists())
}

#[cfg(test)]
pub fn forget_workspace(workspace_id: &str) {
    crate::intent::forget_workspace(workspace_id);
}

pub(crate) fn forget_workspace_destination(
    key: &crate::config::WorkspaceStateKey,
    destination: &str,
) {
    crate::intent::forget_workspace_destination(key, destination);
}

/// Deletions the workspace still owes: listed and not applied, either
/// over budget or kept by the server (`sync::Unapplied`).
///
/// A branch switch produces hundreds at once, and the prototype answered
/// by re-prompting on every save while the workspace drifted quietly.
/// Recording the count lets `status` and `doctor` state the drift out
/// loud, with the step that ends it — which differs by reason, so the
/// reason is recorded too. The count stays a bare number in its own file,
/// the only spelling an earlier ulak reads: two builds share this state
/// while a service is being replaced, and a word beside the number read
/// there as nothing pending at all.
pub(crate) fn record_pending_deletions(
    key: &crate::config::WorkspaceStateKey,
    count: usize,
    why: crate::sync::Unapplied,
) {
    let (Some(path), Some(kept)) = (
        writable_receipt_marker(key, PENDING),
        writable_receipt_marker(key, PENDING_KEPT),
    ) else {
        return;
    };
    if count == 0 || why == crate::sync::Unapplied::OverBudget {
        let _ = std::fs::remove_file(&kept);
    }
    if count == 0 {
        let _ = std::fs::remove_file(path);
        return;
    }
    if why == crate::sync::Unapplied::Kept {
        let _ = write_private(&kept, count.to_string().as_bytes());
    }
    let _ = write_private(&path, count.to_string().as_bytes());
}

const PENDING: &str = "pending";
/// Beside `PENDING` when the server kept the files, holding the count it
/// speaks for: an earlier ulak rewrites the count alone, and a reason left
/// over from a different count must not be believed.
const PENDING_KEPT: &str = "pending-kept";

fn parse_pending(count: &str, kept: Option<&str>) -> Option<(usize, crate::sync::Unapplied)> {
    let number = |text: &str| text.trim().parse::<usize>().ok();
    let count = number(count).filter(|&count| count > 0)?;
    let why = if kept.and_then(number) == Some(count) {
        crate::sync::Unapplied::Kept
    } else {
        crate::sync::Unapplied::OverBudget
    };
    Some((count, why))
}

/// How many deletions are still owed, and why; `None` when none is.
pub(crate) fn pending(
    key: &crate::config::WorkspaceStateKey,
) -> Option<(usize, crate::sync::Unapplied)> {
    let count = std::fs::read_to_string(receipt_marker(key, PENDING)?).ok()?;
    let kept = receipt_marker(key, PENDING_KEPT).and_then(|p| std::fs::read_to_string(p).ok());
    parse_pending(&count, kept.as_deref())
}

pub(crate) fn pending_deletions(key: &crate::config::WorkspaceStateKey) -> usize {
    pending(key).map_or(0, |(count, _)| count)
}

// Each client remembers the UUID it minted; comparing with the server's copy agrees with itself.

pub fn recorded_uuid(workspace_id: &str) -> Option<String> {
    let path = crate::intent::workspace_dir_path(workspace_id)?.join("uuid");
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

pub fn record_uuid(workspace_id: &str, uuid: &str) {
    if let Some(dir) = crate::intent::workspace_dir(workspace_id) {
        let _ = write_private(&dir.join("uuid"), uuid.as_bytes());
    }
}

pub fn recorded_anchor(workspace_id: &str) -> Option<PathBuf> {
    let path = crate::intent::workspace_dir_path(workspace_id)?.join("anchor");
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim_end_matches('\n');
    (!text.is_empty()).then(|| PathBuf::from(text))
}

pub fn record_anchor(workspace_id: &str, anchor: &Path) {
    if let Some(dir) = crate::intent::workspace_dir(workspace_id) {
        let _ = write_private(&dir.join("anchor"), anchor.as_os_str().as_encoded_bytes());
    }
}

/// Only ever widens the recorded anchor: it decides layout only, and narrowing would relayout a
/// workspace that other commands (build vs run, profiles) share.
pub fn workspace_anchor(workspace_id: &str, computed: PathBuf) -> PathBuf {
    widen(recorded_anchor(workspace_id).as_deref(), computed)
}

fn widen(recorded: Option<&Path>, computed: PathBuf) -> PathBuf {
    let Some(recorded) = recorded else {
        return computed;
    };
    if recorded == computed {
        return computed;
    }
    common_ancestor(&[recorded, computed.as_path()])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn sync_receipts_are_partitioned_by_destination() {
        let workspace = crate::config::WorkspaceKey::from_namespace(
            "receipt-tests",
            Path::new("/same/checkout/compose.yaml"),
        )
        .unwrap();
        let a = workspace.state_key("server-a");
        let b = workspace.state_key("server-b");
        forget_workspace(workspace.id());

        mark_synced(&a);
        record_pending_deletions(&a, 7, crate::sync::Unapplied::OverBudget);

        assert!(ever_synced(&a));
        assert!(!ever_synced(&b));
        assert_eq!(pending_deletions(&a), 7);
        assert_eq!(pending_deletions(&b), 0);

        mark_synced(&b);
        record_pending_deletions(&b, 3, crate::sync::Unapplied::OverBudget);
        forget_workspace_destination(&a, "server-a");
        assert!(!ever_synced(&a));
        assert_eq!(pending_deletions(&a), 0);
        assert!(ever_synced(&b));
        assert_eq!(pending_deletions(&b), 3);

        forget_workspace(workspace.id());
    }

    /// The pending marker says why the deletions were left, because the
    /// way out differs: a budget is raised, a file the server kept is not.
    /// The count itself stays the bare number every earlier ulak wrote and
    /// reads; the reason sits beside it and counts only for that number.
    /// Zero, or anything that is not a count, is nothing pending.
    #[test]
    fn the_pending_marker_remembers_why_the_deletions_were_left() {
        use crate::sync::Unapplied::{Kept, OverBudget};
        let workspace = crate::config::WorkspaceKey::from_namespace(
            "pending-why-tests",
            Path::new("/same/checkout/compose.yaml"),
        )
        .unwrap();
        let key = workspace.state_key("server-a");
        forget_workspace(workspace.id());
        assert_eq!(pending(&key), None);

        record_pending_deletions(&key, 2, Kept);
        assert_eq!(pending(&key), Some((2, Kept)));
        assert_eq!(pending_deletions(&key), 2);

        record_pending_deletions(&key, 40, OverBudget);
        assert_eq!(pending(&key), Some((40, OverBudget)));

        record_pending_deletions(&key, 0, Kept);
        assert_eq!(pending(&key), None);
        assert_eq!(pending_deletions(&key), 0);
        forget_workspace(workspace.id());

        assert_eq!(parse_pending("7", None), Some((7, OverBudget)));
        assert_eq!(parse_pending("7\n", Some("7\n")), Some((7, Kept)));
        // An earlier ulak rewrote the count and knows no reason file.
        assert_eq!(parse_pending("9", Some("7")), Some((9, OverBudget)));
        assert_eq!(parse_pending("0", Some("0")), None);
        assert_eq!(parse_pending("", Some("7")), None);
        assert_eq!(parse_pending("7 kept", None), None);

        // And what an earlier ulak reads of ours is the count, whole.
        record_pending_deletions(&key, 2, Kept);
        let bare = std::fs::read_to_string(receipt_marker(&key, PENDING).unwrap()).unwrap();
        assert_eq!(bare.trim().parse::<usize>(), Ok(2));
        forget_workspace(workspace.id());
    }

    /// The UUID claims the checkout's ownership of its remote copies, so
    /// it outlives any single `clean` — but not ALL of them.
    ///
    /// The regression: narrowing `clean` to one destination's receipts
    /// stopped it clearing the claim at all. `settle_uuid` only asks who
    /// owns a workspace when nothing is recorded, so a checkout that had
    /// cleaned its every server still carried a claim, and the next sync
    /// into a deliberately shared namespace would adopt another machine's
    /// workspace in silence instead of refusing an ambiguous owner.
    #[test]
    fn the_last_destination_cleaned_takes_the_checkout_claim_with_it() {
        let workspace = crate::config::WorkspaceKey::from_namespace(
            "claim-tests",
            Path::new("/same/checkout/compose.yaml"),
        )
        .unwrap();
        let a = workspace.state_key("server-a");
        let b = workspace.state_key("server-b");
        forget_workspace(workspace.id());

        record_uuid(workspace.id(), "U-1");
        record_anchor(workspace.id(), Path::new("/same/checkout"));
        mark_synced(&a);
        mark_synced(&b);

        forget_workspace_destination(&a, "server-a");
        assert_eq!(
            recorded_uuid(workspace.id()).as_deref(),
            Some("U-1"),
            "server-b still holds a remote copy this UUID owns"
        );
        assert_eq!(
            recorded_anchor(workspace.id()).as_deref(),
            Some(Path::new("/same/checkout"))
        );

        forget_workspace_destination(&b, "server-b");
        assert_eq!(
            recorded_uuid(workspace.id()),
            None,
            "no remote copy is left for the claim to own"
        );
        assert_eq!(recorded_anchor(workspace.id()), None);

        forget_workspace(workspace.id());
    }

    #[test]
    fn the_first_anchor_on_a_workspace_is_the_one_it_computed() {
        assert_eq!(
            widen(None, PathBuf::from("/w/repo")),
            PathBuf::from("/w/repo")
        );
    }

    #[test]
    fn a_narrower_anchor_widens_to_the_one_the_workspace_already_uses() {
        assert_eq!(
            widen(Some(Path::new("/w")), PathBuf::from("/w/repo")),
            PathBuf::from("/w"),
        );
    }

    #[test]
    fn an_anchor_that_genuinely_widens_is_not_held_back() {
        assert_eq!(
            widen(Some(Path::new("/w/repo")), PathBuf::from("/w")),
            PathBuf::from("/w"),
        );
    }

    #[test]
    fn two_sibling_anchors_resolve_to_the_one_that_holds_both() {
        assert_eq!(
            widen(Some(Path::new("/w/a")), PathBuf::from("/w/b")),
            PathBuf::from("/w"),
        );
    }

    #[test]
    fn an_unchanged_anchor_stays_put() {
        assert_eq!(
            widen(Some(Path::new("/w/repo")), PathBuf::from("/w/repo")),
            PathBuf::from("/w/repo"),
        );
    }

    #[test]
    fn a_unit_test_can_never_reach_the_developers_own_state() {
        let dir = state_dir().expect("tests always have a state dir");
        assert!(
            dir.starts_with(std::env::temp_dir()),
            "a unit test's state must live in the temp dir, not {}",
            dir.display()
        );
        if let Ok(home) = std::env::var("HOME") {
            assert!(
                !dir.starts_with(&home),
                "{} is inside the developer's home",
                dir.display()
            );
        }
    }

    #[test]
    fn globals_are_split_from_the_subcommand() {
        let s = split_globals(&v(&[
            "-f",
            "a.yaml",
            "--file",
            "b.yaml",
            "-p",
            "api",
            "--profile",
            "dev",
            "up",
            "-d",
        ]))
        .unwrap();
        assert_eq!(s.files, vec!["a.yaml", "b.yaml"]);
        assert_eq!(s.project_name.as_deref(), Some("api"));
        assert_eq!(s.profiles, vec!["dev"]);
        assert_eq!(s.rest, v(&["up", "-d"]));
        assert_eq!(s.subcommand.as_deref(), Some("up"));
    }

    #[test]
    fn subcommand_flags_are_never_mistaken_for_globals() {
        let s = split_globals(&v(&["exec", "-T", "db", "psql", "-p", "5432"])).unwrap();
        assert!(s.project_name.is_none());
        assert!(s.files.is_empty());
        assert_eq!(s.subcommand.as_deref(), Some("exec"));
        let s = split_globals(&v(&["logs", "-f", "web"])).unwrap();
        assert!(s.files.is_empty());
        assert_eq!(s.subcommand.as_deref(), Some("logs"));
    }

    #[test]
    fn inline_values_and_passthrough_globals() {
        let s = split_globals(&v(&[
            "--ansi",
            "never",
            "--file=a.yaml",
            "--compatibility",
            "config",
        ]))
        .unwrap();
        assert_eq!(s.files, vec!["a.yaml"]);
        assert_eq!(s.rest, v(&["--ansi", "never", "--compatibility", "config"]));
        assert_eq!(s.subcommand.as_deref(), Some("config"));
    }

    #[test]
    fn an_attached_short_global_is_read_the_way_compose_reads_it() {
        let s = split_globals(&v(&["-papi", "up", "-d"])).unwrap();
        assert_eq!(s.project_name.as_deref(), Some("api"));
        // Captured, so it must not also travel.
        assert_eq!(s.rest, v(&["up", "-d"]));
        assert_eq!(s.subcommand.as_deref(), Some("up"));

        let s = split_globals(&v(&["-fstack.yml", "-fextra.yml", "config"])).unwrap();
        assert_eq!(s.files, vec!["stack.yml", "extra.yml"]);
        assert_eq!(s.rest, v(&["config"]));

        let s = split_globals(&v(&["-p=api", "-f=a.yaml", "up"])).unwrap();
        assert_eq!(s.project_name.as_deref(), Some("api"));
        assert_eq!(s.files, vec!["a.yaml"]);
        assert_eq!(s.rest, v(&["up"]));
    }

    #[test]
    fn an_attached_short_global_with_no_value_stays_loud() {
        let err = split_globals(&v(&["-p=", "up"])).unwrap_err();
        assert!(err.to_string().contains("could not be captured"), "{err}");
        let err = split_globals(&v(&["-p"])).unwrap_err();
        assert!(err.to_string().contains("needs a value"), "{err}");
    }

    #[test]
    fn an_uncapturable_global_is_an_error_not_a_silent_split() {
        let err = split_globals(&v(&["--weird-flag", "-f", "a.yaml", "up"])).unwrap_err();
        assert!(err.to_string().contains("could not be captured"), "{err}");
        let err = split_globals(&v(&["--weird-flag", "-papi", "up"])).unwrap_err();
        assert!(err.to_string().contains("could not be captured"), "{err}");
        assert!(err.to_string().contains("-papi"), "{err}");
    }

    #[test]
    fn a_passthrough_global_is_not_mistaken_for_an_attached_short() {
        let s = split_globals(&v(&["--progress", "plain", "--profile", "dev", "up"])).unwrap();
        assert!(s.project_name.is_none());
        assert_eq!(s.profiles, vec!["dev"]);
        assert_eq!(s.rest, v(&["--progress", "plain", "up"]));
        assert_eq!(s.subcommand.as_deref(), Some("up"));
    }

    #[test]
    fn missing_flag_value_is_reported() {
        let err = split_globals(&v(&["-f"])).unwrap_err();
        assert!(err.to_string().contains("needs a value"));
    }

    #[test]
    fn discovery_walks_up_and_picks_the_override_twin() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("compose.yaml"), "services: {}\n").unwrap();
        std::fs::write(root.join("compose.override.yaml"), "services: {}\n").unwrap();
        let deep = root.join("a/b");
        std::fs::create_dir_all(&deep).unwrap();

        let found = discover(&deep).unwrap();
        assert_eq!(
            found,
            vec![
                root.join("compose.yaml"),
                root.join("compose.override.yaml")
            ]
        );
        let bare = tempfile::tempdir().unwrap();
        let err = discover(bare.path()).unwrap_err();
        assert!(err.to_string().contains("no compose file found"));
    }

    #[test]
    fn identity_is_dockers_own_cascade_as_far_as_argv_can_answer_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("api");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("compose.yaml"), "services: {}\n").unwrap();

        let plain = Invocation::capture_in(&root, &v(&["up", "-d"]), BTreeMap::new()).unwrap();
        assert_eq!(plain.compose_identity(), "api", "rung 5: the directory");

        let named =
            Invocation::capture_in(&root, &v(&["-p", "chosen", "up", "-d"]), BTreeMap::new())
                .unwrap();
        assert_eq!(named.compose_identity(), "chosen", "rung 1: -p");

        let env = BTreeMap::from([("COMPOSE_PROJECT_NAME".to_string(), "fromenv".to_string())]);
        let from_env = Invocation::capture_in(&root, &v(&["up", "-d"]), env.clone()).unwrap();
        assert_eq!(from_env.compose_identity(), "fromenv", "rung 2");

        let both = Invocation::capture_in(&root, &v(&["-p", "chosen", "up"]), env).unwrap();
        assert_eq!(both.compose_identity(), "chosen", "rung 1 beats rung 2");

        // The name picks containers; the path picks the workspace.
        assert_eq!(
            named.workspace_identity_path(),
            plain.workspace_identity_path()
        );
    }

    #[test]
    fn a_p_that_matches_the_directory_is_found_again_by_a_command_without_one() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("api");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("base.yaml"), "services: {}\n").unwrap();
        std::fs::write(root.join("extra.yaml"), "services: {}\n").unwrap();

        let up = Invocation::capture_in(
            &root,
            &v(&["-p", "api", "-f", "base.yaml", "-f", "extra.yaml", "up"]),
            BTreeMap::new(),
        )
        .unwrap();
        let down = Invocation::capture_in(&root, &v(&["-f", "base.yaml", "down"]), BTreeMap::new())
            .unwrap();
        assert_eq!(up.compose_identity(), down.compose_identity());
        assert_eq!(down.compose_identity(), "api");
    }

    #[test]
    fn a_p_the_directory_does_not_name_is_not_remembered_for_the_next_command() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("myrepo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("compose.yaml"), "services: {}\n").unwrap();

        Invocation::capture_in(&root, &v(&["-p", "chosen", "up", "-d"]), BTreeMap::new()).unwrap();
        let after = Invocation::capture_in(&root, &v(&["down"]), BTreeMap::new()).unwrap();
        assert_eq!(
            after.compose_identity(),
            "myrepo",
            "a remembered -p would make this address `chosen`, which docker never would"
        );
    }

    #[test]
    fn compose_file_env_and_owned_vars() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::write(root.join("a.yaml"), "services: {}\n").unwrap();
        std::fs::write(root.join("b.yaml"), "services: {}\n").unwrap();

        let env = BTreeMap::from([
            ("COMPOSE_FILE".to_string(), "a.yaml:b.yaml".to_string()),
            ("COMPOSE_PROFILES".to_string(), "dev, debug".to_string()),
            ("COMPOSE_BAKE".to_string(), "true".to_string()),
            ("PATH".to_string(), "/usr/bin".to_string()),
        ]);
        let inv = Invocation::capture_in(&root, &[], env).unwrap();
        assert_eq!(
            inv.compose_files,
            vec![root.join("a.yaml"), root.join("b.yaml")]
        );
        assert_eq!(inv.profiles, vec!["dev", "debug"]);
        assert_eq!(
            inv.compose_env.keys().collect::<Vec<_>>(),
            vec!["COMPOSE_BAKE"]
        );
    }

    #[test]
    fn owned_compose_environment_selects_the_current_invocation() {
        assert!(
            !OWNED_COMPOSE_ENV.is_empty(),
            "the owned set must be tested"
        );
        for name in OWNED_COMPOSE_ENV {
            let env = BTreeMap::from([(name.to_string(), "selected".to_string())]);
            assert!(
                any_owned_compose_environment(|candidate| {
                    env.get(candidate).is_some_and(|value| !value.is_empty())
                }),
                "{name} was not treated as current input"
            );
        }
        let env = BTreeMap::from([
            ("COMPOSE_FILE".to_string(), String::new()),
            ("COMPOSE_BAKE".to_string(), "true".to_string()),
        ]);
        assert!(!any_owned_compose_environment(|candidate| {
            env.get(candidate).is_some_and(|value| !value.is_empty())
        }));
    }

    #[test]
    fn project_dir_follows_the_first_file_and_the_override() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let sub = root.join("stack");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("a.yaml"), "services: {}\n").unwrap();

        let inv = Invocation::capture_in(&root, &v(&["-f", "stack/a.yaml", "up"]), BTreeMap::new())
            .unwrap();
        assert_eq!(inv.project_dir, sub);
        assert_eq!(inv.default_name(), "stack");

        let inv = Invocation::capture_in(
            &root,
            &v(&["-f", "stack/a.yaml", "--project-directory", "."]),
            BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(inv.project_dir, root);
    }

    #[test]
    fn a_file_selection_is_not_remembered_for_the_next_command() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let alternate = root.join("alternate");
        std::fs::create_dir_all(&alternate).unwrap();
        std::fs::write(root.join("compose.yaml"), "services: {}\n").unwrap();
        std::fs::write(alternate.join("stack.yaml"), "services: {}\n").unwrap();

        let selected = Invocation::capture_in(
            &root,
            &v(&["-f", "alternate/stack.yaml", "up", "-d"]),
            BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(selected.project_dir, alternate);

        let bare = Invocation::capture_in(&root, &v(&["down"]), BTreeMap::new()).unwrap();
        assert_eq!(bare.compose_files, vec![root.join("compose.yaml")]);
        assert_eq!(bare.project_dir, root);
    }
}
