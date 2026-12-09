//! The compose footprint: exactly which local paths this stack needs.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::compose::{self, RefKind};
use crate::config::Project;
use crate::dockerignore::{BuildContext, BuildFilter};
use crate::invocation::{anchor_rel, common_ancestor};
use crate::ssh::{Ssh, sh_quote};
use crate::ui::{self, fail};
use crate::walk;

/// Bumping this invalidates every cached footprint.
const CACHE_VERSION: u32 = 5;
const MAX_ROUNDS: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Why {
    ComposeFile,
    EnvFile,
    Volume,
    Build,
    Config,
    Secret,
    Watch,
}

impl Why {
    pub fn label(self) -> &'static str {
        match self {
            Why::ComposeFile => "compose",
            Why::EnvFile => "env_file",
            Why::Volume => "volume",
            Why::Build => "build",
            Why::Config => "config",
            Why::Secret => "secret",
            Why::Watch => "watch",
        }
    }

    fn from_kind(kind: RefKind) -> Why {
        match kind {
            RefKind::Volume => Why::Volume,
            RefKind::Build => Why::Build,
            RefKind::Config => Why::Config,
            RefKind::Secret => Why::Secret,
            RefKind::Watch => Why::Watch,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub local: PathBuf,
    pub is_dir: bool,
    pub exists: bool,
    #[serde(default)]
    pub empty: bool,
    pub why: Why,
    pub service: String,
    pub writable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerRef {
    pub source: String,
    pub why: Why,
    pub service: String,
    pub writable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Footprint {
    pub anchor: PathBuf,
    pub entries: Vec<Entry>,
    pub server_refs: Vec<ServerRef>,
    pub whole_anchor: bool,
    #[serde(default)]
    pub contexts: Vec<BuildContext>,
    #[serde(default)]
    pub pinned: Vec<PathBuf>,
    #[serde(default)]
    pub model_json: String,
}

impl Footprint {
    pub fn sync_dirs(&self) -> Vec<PathBuf> {
        if self.whole_anchor {
            return vec![self.anchor.clone()];
        }
        dedup_sorted(
            self.entries
                .iter()
                .filter(|e| e.is_dir && e.exists)
                .map(|e| e.local.clone())
                .collect(),
        )
    }

    pub fn watch_dirs(&self) -> Vec<PathBuf> {
        if self.whole_anchor {
            return vec![self.anchor.clone()];
        }
        let mut dirs = self.sync_dirs();
        dirs.extend(
            self.entries
                .iter()
                .filter(|e| !e.is_dir)
                .filter_map(|e| e.local.parent().map(Path::to_path_buf)),
        );
        let dirs = dedup_sorted(dirs);
        dirs.iter()
            .filter(|d| !dirs.iter().any(|o| *o != **d && d.starts_with(o)))
            .cloned()
            .collect()
    }

    pub fn settle_anchor(&mut self, workspace_id: &str) {
        let anchor = crate::invocation::workspace_anchor(workspace_id, self.anchor.clone());
        if anchor != self.anchor {
            self.whole_anchor = self.entries.iter().any(|e| e.is_dir && e.local == anchor);
            self.anchor = anchor;
        }
    }

    pub fn build_filter(&self) -> BuildFilter {
        BuildFilter::new(&self.contexts, &self.pinned)
    }

    pub fn filter_rules(&self) -> Vec<String> {
        if self.whole_anchor {
            return Vec::new();
        }
        let mut sorted: Vec<&Entry> = self.entries.iter().collect();
        sorted.sort_by(|a, b| a.local.cmp(&b.local));

        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut rules = Vec::new();
        for e in sorted {
            // A missing path gets no rule: the filter runs both ways, so including it
            // would pull whatever the container wrote there home on the pull.
            if !e.exists {
                continue;
            }
            let Some(rel) = anchor_rel(&self.anchor, &e.local) else {
                continue;
            };
            let parts: Vec<&str> = rel.split('/').collect();
            // Every ancestor must be included or rsync never descends.
            for i in 1..parts.len() {
                let dir = parts[..i].join("/");
                if seen.insert(dir.clone()) {
                    rules.push(format!("+ {}/", walk::rsync_filter_pattern(&dir)));
                }
            }
            if !seen.insert(rel.clone()) {
                continue;
            }
            let pattern = walk::rsync_filter_pattern(&rel);
            if e.is_dir {
                rules.push(format!("+ {pattern}/"));
                rules.push(format!("+ {pattern}/***"));
            } else {
                rules.push(format!("+ {pattern}"));
            }
        }
        rules.push("- *".into());
        rules
    }
}

pub fn resolve_cached(project: &Project, ssh: &Ssh, dest: &str) -> Result<Footprint> {
    let inputs = input_signature(project, dest);
    let workspace_id = project.workspace_id();
    if let Some(cached) = load_cache(workspace_id, &inputs)
        && cached.version == CACHE_VERSION
        && cached.inputs == inputs
        && implicit_dot_env_matches(&project.inv.project_dir, cached.implicit_dot_env)
        && stamps_match(&cached.stamp)
    {
        return Ok(cached.footprint);
    }
    let (footprint, bootstrapped) = resolve(project, ssh)?;
    announce_a_wide_anchor(project, &footprint.anchor);
    store_cache(
        workspace_id,
        &Cached {
            version: CACHE_VERSION,
            inputs,
            destination: dest.to_string(),
            implicit_dot_env: bootstrapped
                .iter()
                .any(|path| path == &implicit_dot_env(&project.inv.project_dir)),
            stamp: bootstrapped.iter().filter_map(stamp_of).collect(),
            footprint: footprint.clone(),
        },
    );
    Ok(footprint)
}

fn announce_a_wide_anchor(project: &Project, anchor: &Path) {
    let home = crate::config::home_dir().ok();
    if !anchor_reaches_past_a_project(anchor, home.as_deref()) {
        return;
    }
    ui::warn(&format!(
        "this stack names a path outside its own directory, so the workspace layout starts at {} — only footprint paths travel, laid out relative to that root",
        anchor.display()
    ));
    let doctor = crate::management::root_command(project, &["doctor"]);
    ui::dim(&format!("    see exactly what travels: {doctor}"));
    ui::dim(
        "    to keep it narrow, move that file into the project or reference it by an absolute path the server already has",
    );
}

pub fn anchor_reaches_past_a_project(anchor: &Path, home: Option<&Path>) -> bool {
    anchor == Path::new("/") || home.is_some_and(|h| h.starts_with(anchor))
}

pub fn resolve(project: &Project, ssh: &Ssh) -> Result<(Footprint, Vec<PathBuf>)> {
    // Per-pid: one shared bootstrap dir let the CLI and the service empty each
    // other's files mid-resolve.
    let boot_rel_dir = format!(
        "{}/bootstrap.{}",
        project.remote_workspace_root(),
        std::process::id()
    );
    let mut set: Vec<PathBuf> = Vec::new();
    for f in &project.inv.compose_files {
        push_unique(&mut set, f.clone());
    }
    for f in &project.inv.env_files {
        push_unique(&mut set, f.clone());
    }
    // Compose auto-loads `.env` from the project directory; without it
    // interpolation silently resolves to empty strings.
    let dot_env = implicit_dot_env(&project.inv.project_dir);
    if dot_env.is_file() {
        push_unique(&mut set, dot_env);
    }

    ssh.run_checked(
        &format!(
            "umask 077 && rm -rf {d} && mkdir -p {d} && chmod 700 {d}",
            d = sh_quote(&boot_rel_dir)
        ),
        "preparing the bootstrap directory",
    )?;

    for round in 0..MAX_ROUNDS {
        push_bootstrap(ssh, project, &boot_rel_dir, &set)?;
        let script = format!(
            "cd {d} || exit 9\n\
             echo '==ULAK:root=='; pwd\n\
             echo '==ULAK:resolved=='; {RESOLVED_ROOT}\n\
             echo '==ULAK:model=='\n\
             {cmd}\n",
            d = sh_quote(&boot_rel_dir),
            cmd = bootstrap_config_cmd(project),
        );
        let out = ssh.run_script(&script)?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let (boot_abs, resolved, model) = split_markers(&stdout);
        let boot_abs = boot_abs.trim().to_string();
        if boot_abs.is_empty() {
            return Err(fail!(
                "the bootstrap directory could not be read on {}:\n    {}",
                ssh.dest,
                stderr.lines().take(4).collect::<Vec<_>>().join("\n    ")
            )
            .now(format!("check the server by hand: ssh {} true", ssh.dest))
            .into_err());
        }
        let resolved = resolved.trim();
        let boot = Boot {
            resolved: if resolved.is_empty() {
                boot_abs.clone()
            } else {
                resolved.to_string()
            },
            abs: boot_abs,
        };

        if out.status.success() && model.trim_start().starts_with(['{', '[']) {
            let footprint = build(project, &boot, model, &set)?;
            clear_bootstrap(ssh, project, &boot_rel_dir);
            return Ok((footprint, set));
        }

        let grown: Vec<PathBuf> = missing_local_paths(&stderr, &boot)
            .into_iter()
            .filter(|p| p.is_file() && !set.contains(p))
            .collect();
        // Deliberately NOT cleared on failure: the error tells the user to cd here.
        if grown.is_empty() || round + 1 == MAX_ROUNDS {
            return Err(model_failure(&boot_rel_dir, ssh, &boot, &stderr));
        }
        for p in grown {
            ui::dim(&format!("bootstrap also needs {}", p.display()));
            set.push(p);
        }
    }
    unreachable!("the loop returns on both exits")
}

// `pwd -P` resolves every symlink; compose resolves only the first.
const RESOLVED_ROOT: &str = r#"( d=$PWD; f=; while [ -n "$d" ]; do [ -L "$d" ] && f=$d; d=${d%/*}; done; if [ -n "$f" ]; then printf '%s%s\n' "$(cd -P "$f" && pwd -P)" "${PWD#"$f"}"; else pwd; fi )"#;

fn clear_bootstrap(ssh: &Ssh, project: &Project, boot_rel_dir: &str) {
    let home = project.remote_workspace_root();
    let _ = ssh.run_checked(
        &format!(
            "rm -rf {d}; \
             find {h} -maxdepth 1 -name 'bootstrap*' -mmin +1440 -exec rm -rf {{}} \\; \
             2>/dev/null; true",
            d = sh_quote(boot_rel_dir),
            h = sh_quote(&home),
        ),
        "clearing the bootstrap directory",
    );
}

struct Boot {
    abs: String,
    resolved: String,
}

impl Boot {
    #[cfg(test)]
    fn at(abs: &str) -> Boot {
        Boot {
            abs: abs.into(),
            resolved: abs.into(),
        }
    }

    fn rel_of(local: &Path) -> String {
        local.to_string_lossy().trim_start_matches('/').to_string()
    }

    fn back(&self, remote: &str) -> Option<PathBuf> {
        [&self.abs, &self.resolved].into_iter().find_map(|root| {
            let rest = remote.strip_prefix(root.as_str())?;
            rest.starts_with('/').then(|| PathBuf::from(rest))
        })
    }
}

fn bootstrap_config_cmd(project: &Project) -> String {
    let inv = &project.inv;
    let mut cmd = format!("{}docker compose", compose::env_prefix(&inv.compose_env));
    let mut flag = |name: &str, value: &str| {
        cmd.push(' ');
        cmd.push_str(name);
        cmd.push(' ');
        cmd.push_str(&sh_quote(value));
    };
    if let Some(name) = project.compose_model_project_name() {
        flag("-p", name);
    }
    for f in &inv.compose_files {
        flag("-f", &Boot::rel_of(f));
    }
    flag("--project-directory", &Boot::rel_of(&inv.project_dir));
    for p in &inv.profiles {
        flag("--profile", p);
    }
    for e in &inv.env_files {
        flag("--env-file", &Boot::rel_of(e));
    }
    cmd.push_str(" config --format json");
    cmd
}

fn push_bootstrap(ssh: &Ssh, project: &Project, boot_rel_dir: &str, set: &[PathBuf]) -> Result<()> {
    use std::process::Command;

    let rsync = crate::rsync::local_rsync()?;
    let mut cmd = Command::new(&rsync);
    cmd.args([
        "--relative",
        "--links",
        "--perms",
        "--times",
        "--compress",
        "--from0",
        "--files-from=-",
        "--timeout=60",
    ]);
    cmd.arg("-e").arg(ssh.rsync_transport());
    cmd.arg("--");
    cmd.arg("/");
    cmd.arg(format!("{}:{}/", ssh.dest, boot_rel_dir));

    let payload: Vec<u8> = set
        .iter()
        .flat_map(|p| {
            let mut v = Boot::rel_of(p).into_bytes();
            v.push(0);
            v
        })
        .collect();
    let out = crate::proc::run_bounded(&mut cmd, Some(payload), crate::proc::BOOTSTRAP)?;
    crate::audit::record_command("rsync", &cmd, out.status.code());
    if out.timed_out {
        return Err(fail!(
            "sending the compose files to {} took longer than {}s and was stopped",
            ssh.dest,
            crate::proc::BOOTSTRAP.as_secs()
        )
        .now(format!(
            "check the link: ssh -o ConnectTimeout=10 {} true",
            ssh.dest
        ))
        .now("then rerun the command")
        .into_err());
    }
    if !out.status.success() {
        let doctor = crate::management::root_command(project, &["doctor"]);
        return Err(fail!(
            "the compose files could not be sent to {} for resolving:\n    {}",
            ssh.dest,
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .take(4)
                .collect::<Vec<_>>()
                .join("\n    ")
        )
        .now(format!("run the preflight checks: {doctor}"))
        .into_err());
    }
    Ok(())
}

fn build(project: &Project, boot: &Boot, model_json: &str, set: &[PathBuf]) -> Result<Footprint> {
    let model = compose::parse_model(model_json)?;
    let mut entries: Vec<Entry> = Vec::new();

    for f in set {
        entries.push(Entry {
            is_dir: false,
            exists: f.exists(),
            empty: false,
            why: if project.inv.compose_files.contains(f) {
                Why::ComposeFile
            } else {
                Why::EnvFile
            },
            local: f.clone(),
            service: String::new(),
            writable: false,
        });
    }
    Ok(assemble(&model, boot, model_json, entries))
}

fn assemble(
    model: &compose::Model,
    boot: &Boot,
    model_json: &str,
    mut entries: Vec<Entry>,
) -> Footprint {
    let mut server_refs: Vec<ServerRef> = Vec::new();
    model_entries(model, boot, &mut entries, &mut server_refs);

    entries.sort_by(|a, b| a.local.cmp(&b.local).then(a.why.label().cmp(b.why.label())));
    entries.dedup_by(|a, b| a.local == b.local && a.why == b.why && a.service == b.service);
    let contexts = model_contexts(&entries, model, boot);
    let pinned = pinned_paths(&entries, &own_contexts(model, boot));
    let entries = drop_contained(entries);

    let anchor = common_ancestor(
        &entries
            .iter()
            .map(|e| {
                if e.is_dir {
                    e.local.as_path()
                } else {
                    e.local.parent().unwrap_or(&e.local)
                }
            })
            .collect::<Vec<_>>(),
    );
    let whole_anchor = entries.iter().any(|e| e.is_dir && e.local == anchor);

    Footprint {
        anchor,
        entries,
        server_refs,
        whole_anchor,
        contexts,
        pinned,
        model_json: model_json.to_string(),
    }
}

fn model_entries(
    model: &compose::Model,
    boot: &Boot,
    entries: &mut Vec<Entry>,
    server_refs: &mut Vec<ServerRef>,
) {
    for r in compose::local_refs(model) {
        match boot.back(&r.source) {
            Some(local) => {
                let exists = local.exists();
                let empty = exists
                    && local.is_dir()
                    && std::fs::read_dir(&local).is_ok_and(|mut d| d.next().is_none());
                entries.push(Entry {
                    // A path compose has not created yet is a directory for mounts and build
                    // contexts, a file otherwise — the same assumption docker makes.
                    is_dir: if exists {
                        local.is_dir()
                    } else {
                        matches!(r.kind, RefKind::Volume | RefKind::Build)
                    },
                    exists,
                    empty,
                    why: Why::from_kind(r.kind),
                    local,
                    service: r.service,
                    writable: r.writable,
                });
            }
            None => server_refs.push(ServerRef {
                source: r.source,
                why: Why::from_kind(r.kind),
                service: r.service,
                writable: r.writable,
            }),
        }
    }
}

fn dockerfile_map(model: &compose::Model, boot: &Boot) -> BTreeMap<PathBuf, PathBuf> {
    let mut out: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for (ctx, df) in compose::builds(model) {
        let Some(root) = boot.back(&ctx) else {
            continue;
        };
        let local = if df.starts_with('/') {
            match boot.back(&df) {
                Some(p) => p,
                None => continue,
            }
        } else {
            root.join(&df)
        };
        out.entry(root).or_insert(local);
    }
    out
}

fn build_contexts(
    entries: &[Entry],
    dockerfiles: &BTreeMap<PathBuf, PathBuf>,
) -> Vec<BuildContext> {
    let mut out: Vec<BuildContext> = entries
        .iter()
        .filter(|e| e.why == Why::Build && e.is_dir && e.exists)
        .map(|e| BuildContext {
            dockerfile: dockerfiles.get(&e.local).cloned(),
            root: e.local.clone(),
        })
        .collect();
    out.sort_by(|a, b| a.root.cmp(&b.root));
    out.dedup();
    out
}

fn model_contexts(entries: &[Entry], model: &compose::Model, boot: &Boot) -> Vec<BuildContext> {
    let mut out = build_contexts(entries, &dockerfile_map(model, boot));
    out.extend(
        compose::additional_context_dirs(model)
            .iter()
            .filter_map(|dir| boot.back(dir))
            .filter(|root| root.is_dir())
            .map(|root| BuildContext {
                root,
                dockerfile: None,
            }),
    );
    out.sort_by(|a, b| a.root.cmp(&b.root).then(a.dockerfile.cmp(&b.dockerfile)));
    out.dedup();
    out
}

fn own_contexts(model: &compose::Model, boot: &Boot) -> BTreeMap<String, PathBuf> {
    model
        .services
        .iter()
        .filter_map(|(name, service)| {
            let ctx = service.build.as_ref()?.context.as_deref()?;
            Some((name.clone(), boot.back(ctx)?))
        })
        .collect()
}

fn pinned_paths(entries: &[Entry], own_contexts: &BTreeMap<String, PathBuf>) -> Vec<PathBuf> {
    let narrowed_by_own_build = |e: &Entry| {
        e.why == Why::Watch
            && own_contexts
                .get(&e.service)
                .is_some_and(|ctx| e.local.starts_with(ctx))
    };
    let mut out: Vec<PathBuf> = entries
        .iter()
        .filter(|e| e.why != Why::Build && !narrowed_by_own_build(e))
        .map(|e| e.local.clone())
        .collect();
    out.sort();
    out.dedup();
    out
}

fn drop_contained(entries: Vec<Entry>) -> Vec<Entry> {
    let dirs: Vec<PathBuf> = entries
        .iter()
        .filter(|e| e.is_dir)
        .map(|e| e.local.clone())
        .collect();
    entries
        .into_iter()
        .filter(|e| !dirs.iter().any(|d| *d != e.local && e.local.starts_with(d)))
        .collect()
}

fn dedup_sorted(mut v: Vec<PathBuf>) -> Vec<PathBuf> {
    v.sort();
    v.dedup();
    v
}

fn push_unique(set: &mut Vec<PathBuf>, p: PathBuf) {
    if !set.contains(&p) {
        set.push(p);
    }
}

fn missing_local_paths(stderr: &str, boot: &Boot) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for token in stderr.split_whitespace() {
        let token = token.trim_matches(|c| matches!(c, ':' | ',' | '"' | '\'' | '.'));
        if let Some(local) = boot.back(token)
            && !out.contains(&local)
        {
            out.push(local);
        }
    }
    out
}

fn model_failure(boot_rel_dir: &str, ssh: &Ssh, boot: &Boot, stderr: &str) -> anyhow::Error {
    let detail: String = stderr
        .lines()
        .filter(|l| !l.trim().is_empty())
        .take(6)
        .map(|l| l.replace(&boot.abs, "").replace(&boot.resolved, ""))
        .collect::<Vec<_>>()
        .join("\n    ");
    let named: Vec<String> = missing_local_paths(stderr, boot)
        .iter()
        .filter(|p| !p.exists())
        .map(|p| p.display().to_string())
        .collect();

    let mut f = fail!(
        "your compose files did not resolve: `docker compose config` on {} rejected them:\n    {detail}",
        ssh.dest
    );
    if !named.is_empty() {
        f = f
            .now(format!(
                "these paths do not exist on this machine: {}",
                named.join(", ")
            ))
            .now("create them, or fix the reference in the compose file");
    } else {
        f = f
            .now("if the file is outside the compose files' own directories (an `include:` or an `env_file:` reached elsewhere), name it explicitly: ulak docker compose --env-file <path> …")
            .now("if it should live on the SERVER, reference it with an absolute path instead of a relative one");
    }
    f.now(format!(
        "reproduce it: ssh {} 'cd {boot_rel_dir} && docker compose config'",
        ssh.dest
    ))
    .now("if plain `docker compose config` fails locally too, fix the compose file first — Ulak only relays what compose said")
    .into_err()
}

fn split_markers(stdout: &str) -> (&str, &str, &str) {
    let after_root = stdout
        .split_once("==ULAK:root==")
        .map(|(_, r)| r)
        .unwrap_or("");
    let (head, model) = after_root.split_once("==ULAK:model==").unwrap_or(("", ""));
    let (root, resolved) = head.split_once("==ULAK:resolved==").unwrap_or((head, ""));
    (root, resolved, model)
}

#[derive(Debug, Serialize, Deserialize)]
struct Cached {
    version: u32,
    inputs: String,
    #[serde(default)]
    destination: String,
    #[serde(default)]
    implicit_dot_env: bool,
    stamp: Vec<Stamp>,
    footprint: Footprint,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct Stamp {
    path: String,
    mtime: u64,
    len: u64,
}

fn implicit_dot_env(project_dir: &Path) -> PathBuf {
    project_dir.join(".env")
}

fn implicit_dot_env_matches(project_dir: &Path, expected: bool) -> bool {
    implicit_dot_env(project_dir).is_file() == expected
}

fn input_signature(project: &Project, dest: &str) -> String {
    let env: BTreeMap<_, _> = project.inv.compose_env.iter().collect();
    format!(
        "{dest}|{}|model-project={:?}|{}|{:?}|{:?}",
        // Keyed on the LOCAL name: the resolved one is what this key guards.
        project.inv.compose_identity(),
        project.compose_model_project_name(),
        project.inv.flags_line(),
        project.inv.profiles,
        env
    )
}

fn stamp_of(path: &PathBuf) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(Stamp {
        path: path.to_string_lossy().into_owned(),
        mtime: meta
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs(),
        len: meta.len(),
    })
}

fn stamps_match(stamps: &[Stamp]) -> bool {
    !stamps.is_empty()
        && stamps
            .iter()
            .all(|s| stamp_of(&PathBuf::from(&s.path)).is_some_and(|now| now == *s))
}

fn cache_path(workspace_id: &str, inputs: &str) -> Option<PathBuf> {
    let variant = crate::hashid::fnv1a128_hex(inputs.as_bytes());
    Some(
        crate::invocation::state_dir()?
            .join("footprints")
            .join(format!("{workspace_id}-{variant}.json")),
    )
}

fn load_cache(workspace_id: &str, inputs: &str) -> Option<Cached> {
    let bytes = std::fs::read(cache_path(workspace_id, inputs)?).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn store_cache(workspace_id: &str, cached: &Cached) {
    let Some(path) = cache_path(workspace_id, &cached.inputs) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = crate::invocation::private_dir(dir);
    }
    if let Ok(json) = serde_json::to_vec_pretty(cached) {
        // Temp + rename: the CLI and the service may write this concurrently.
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        let written = crate::invocation::write_private(&tmp, &json).is_ok();
        if written && std::fs::rename(&tmp, &path).is_ok() {
            return;
        }
        if tmp.exists() {
            let _ = std::fs::remove_file(tmp);
        }
    }
}

pub fn forget_cache_destination(workspace_id: &str, destination: &str) {
    let Some(root) = crate::invocation::state_dir().map(|dir| dir.join("footprints")) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let prefix = format!("{workspace_id}-");
    for path in entries.flatten().map(|entry| entry.path()) {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.starts_with(&prefix) || !name.ends_with(".json") {
            continue;
        }
        let cached = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Cached>(&bytes).ok());
        if cached.as_ref().is_none_or(|cached| {
            cached.version != CACHE_VERSION || cached.destination == destination
        }) {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project_at(root: &Path, args: &[&str]) -> Project {
        std::fs::write(root.join("compose.yaml"), "services: {}\n").unwrap();
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
        let inv = crate::invocation::Invocation::capture_in(root, &args, BTreeMap::new()).unwrap();
        let identity = inv.compose_identity();
        let workspace_key = crate::config::WorkspaceKey::from_namespace(
            "footprint-tests",
            inv.workspace_identity_path(),
        )
        .unwrap();
        Project {
            inv,
            config_home: root.to_path_buf(),
            anchor: root.to_path_buf(),
            name: "project".into(),
            identity,
            stack_pin: None,
            config: crate::config::Config::default(),
            workspace_key,
        }
    }

    #[test]
    fn one_workspace_keeps_each_invocations_footprint_cache() {
        let a = cache_path("0123456789abcdef", "project=a").unwrap();
        let b = cache_path("0123456789abcdef", "project=b").unwrap();
        assert_ne!(a, b);
        for path in [a, b] {
            let name = path.file_name().unwrap().to_string_lossy();
            assert!(name.starts_with("0123456789abcdef-"));
            assert!(name.ends_with(".json"));
        }
    }

    #[test]
    fn cleaning_one_destination_keeps_the_other_destinations_model_cache() {
        let workspace = format!("cache-destination-{}", std::process::id());
        for (inputs, destination) in [("model-a", "server-a"), ("model-b", "server-b")] {
            store_cache(
                &workspace,
                &Cached {
                    version: CACHE_VERSION,
                    inputs: inputs.to_string(),
                    destination: destination.to_string(),
                    implicit_dot_env: false,
                    stamp: Vec::new(),
                    footprint: fp("/repo", Vec::new()),
                },
            );
        }

        forget_cache_destination(&workspace, "server-a");
        assert!(load_cache(&workspace, "model-a").is_none());
        assert!(load_cache(&workspace, "model-b").is_some());
        forget_cache_destination(&workspace, "server-b");
    }

    #[test]
    fn the_implicit_dot_env_candidate_invalidates_each_transition() {
        let root = tempfile::tempdir().unwrap();
        let project = project_at(root.path(), &[]);
        let dir = project.inv.project_dir.clone();
        let signature = input_signature(&project, "server");
        let dot_env = implicit_dot_env(&dir);
        assert_eq!(dot_env.parent(), Some(dir.as_path()));
        assert_eq!(dot_env.file_name().unwrap(), ".env");
        assert!(implicit_dot_env_matches(&dir, false));

        std::fs::write(&dot_env, b"COMPOSE_PROJECT_NAME=new\n").unwrap();
        assert_eq!(
            input_signature(&project, "server"),
            signature,
            "existence belongs to cache validation, not a reusable old slot"
        );
        assert!(!implicit_dot_env_matches(&dir, false));
        assert!(implicit_dot_env_matches(&dir, true));

        std::fs::remove_file(&dot_env).unwrap();
        assert!(!implicit_dot_env_matches(&dir, true));
        assert!(implicit_dot_env_matches(&dir, false));
    }

    #[test]
    fn historical_model_resolution_and_its_cache_share_one_project_name_pin() {
        let root = tempfile::tempdir().unwrap();
        let mut project = project_at(root.path(), &[]);
        let ordinary = bootstrap_config_cmd(&project);
        assert!(
            !ordinary.contains(" -p "),
            "unexpected name pin: {ordinary}"
        );
        let ordinary_signature = input_signature(&project, "server");

        project.pin_existing_stack("server", "historical");
        let historical = bootstrap_config_cmd(&project);
        assert!(
            historical.contains(" -p historical "),
            "the stored identity did not reach Compose config: {historical}"
        );
        assert_ne!(
            input_signature(&project, "server"),
            ordinary_signature,
            "a historical model must not reuse a foreground model's cache"
        );
    }

    #[test]
    fn an_anchor_at_the_home_directory_or_the_root_is_no_longer_a_project() {
        let home = Path::new("/home/dev");
        for (anchor, wide, why) in [
            (
                "/home/dev/repo",
                false,
                "the ordinary case, and by far the common one",
            ),
            (
                "/home/dev",
                true,
                "an absolute --env-file beside the checkout lifts it here",
            ),
            ("/home", true, "above the home directory is wider still"),
            (
                "/",
                true,
                "two absolute paths in different roots share only this",
            ),
            (
                "/srv/stacks/app",
                false,
                "a project outside the home directory is still a project",
            ),
        ] {
            assert_eq!(
                anchor_reaches_past_a_project(Path::new(anchor), Some(home)),
                wide,
                "{anchor}: {why}"
            );
        }
        assert!(anchor_reaches_past_a_project(Path::new("/"), None));
        assert!(!anchor_reaches_past_a_project(Path::new("/srv/app"), None));
    }

    fn entry(local: &str, is_dir: bool) -> Entry {
        Entry {
            local: PathBuf::from(local),
            is_dir,
            exists: true,
            empty: false,
            why: if is_dir {
                Why::Volume
            } else {
                Why::ComposeFile
            },
            service: "web".into(),
            writable: false,
        }
    }

    fn fp(anchor: &str, entries: Vec<Entry>) -> Footprint {
        let whole_anchor = entries
            .iter()
            .any(|e| e.is_dir && e.local == Path::new(anchor));
        Footprint {
            anchor: PathBuf::from(anchor),
            entries,
            server_refs: vec![],
            whole_anchor,
            contexts: vec![],
            pinned: vec![],
            model_json: String::new(),
        }
    }

    #[test]
    fn a_narrower_model_widens_to_the_recorded_anchor() {
        let workspace = crate::config::WorkspaceKey::from_namespace(
            "footprint-anchor-tests",
            Path::new("/w/repo/compose.yaml"),
        )
        .unwrap();
        crate::invocation::forget_workspace(workspace.id());

        let mut first = fp("/w/repo", vec![entry("/w/repo", true)]);
        first.settle_anchor(workspace.id());
        assert_eq!(
            first.anchor,
            PathBuf::from("/w/repo"),
            "nothing recorded yet"
        );
        assert!(first.whole_anchor);

        crate::invocation::record_anchor(workspace.id(), Path::new("/w"));
        let mut narrow = fp("/w/repo", vec![entry("/w/repo", true)]);
        narrow.settle_anchor(workspace.id());
        assert_eq!(narrow.anchor, PathBuf::from("/w"));
        assert!(
            !narrow.whole_anchor,
            "the project dir is one entry under the wider anchor, not all of it"
        );

        crate::invocation::forget_workspace(workspace.id());
    }

    #[test]
    fn back_mapping_survives_any_number_of_dot_dots() {
        let boot = Boot::at("/home/dev/.ulak/workspaces/ab/bootstrap");
        assert_eq!(
            boot.back("/home/dev/.ulak/workspaces/ab/bootstrap/Users/me/repo/shared/x"),
            Some(PathBuf::from("/Users/me/repo/shared/x"))
        );
        assert_eq!(boot.back("/etc/localtime"), None);
        assert_eq!(boot.back("/root/tilde-expanded"), None);
        assert_eq!(
            boot.back("/home/dev/.ulak/workspaces/ab/bootstrap-x/y"),
            None
        );
        assert_eq!(
            Boot::rel_of(Path::new("/Users/me/a.yaml")),
            "Users/me/a.yaml"
        );
    }

    #[test]
    fn filter_rules_include_ancestors_and_nothing_else() {
        let f = fp(
            "/repo",
            vec![
                entry("/repo/stack", true),
                entry("/repo/api/settings", true),
                entry("/repo/stack/compose.yaml", false),
                entry("/repo/top.env", false),
            ],
        );
        let f = fp("/repo", drop_contained(f.entries));
        let rules = f.filter_rules();
        assert_eq!(
            rules,
            vec![
                "+ /api/",
                "+ /api/settings/",
                "+ /api/settings/***",
                "+ /stack/",
                "+ /stack/***",
                "+ /top.env",
                "- *",
            ]
        );
    }

    #[test]
    fn a_whole_project_mount_needs_no_narrowing() {
        let f = fp("/repo", vec![entry("/repo", true)]);
        assert!(f.whole_anchor);
        assert!(f.filter_rules().is_empty());
        assert_eq!(f.sync_dirs(), vec![PathBuf::from("/repo")]);
    }

    #[test]
    fn what_narrows_a_whole_anchor_depends_on_why_it_is_whole() {
        let mut ctx = entry("/repo", true);
        ctx.why = Why::Build;
        let files = BTreeMap::from([(PathBuf::from("/repo"), PathBuf::from("/repo/Dockerfile"))]);
        assert_eq!(
            build_contexts(&[ctx], &files),
            vec![BuildContext {
                root: PathBuf::from("/repo"),
                dockerfile: Some(PathBuf::from("/repo/Dockerfile")),
            }],
            "a build context is narrowable — by its own .dockerignore"
        );

        let mut mount = entry("/repo", true);
        mount.why = Why::Volume;
        assert!(
            build_contexts(&[mount.clone()], &BTreeMap::new()).is_empty(),
            "a bind mount is not a build context and nothing narrows it"
        );
        assert_eq!(
            pinned_paths(&[mount], &BTreeMap::new()),
            vec![PathBuf::from("/repo")],
            "…it is pinned instead, so no other build's ignore file can touch it"
        );
    }

    #[test]
    fn a_path_that_is_not_here_gets_no_rule_at_all() {
        let mut absent = entry("/repo/volumes/db/data", true);
        absent.exists = false;
        let f = fp("/repo", vec![absent, entry("/repo/volumes/api", true)]);
        let rules = f.filter_rules();
        assert!(
            !rules.iter().any(|r| r.contains("db/data")),
            "an absent path must not be included: {rules:?}"
        );
        assert!(
            rules.iter().any(|r| r == "+ /volumes/api/***"),
            "…while the ones that ARE here still travel: {rules:?}"
        );
    }

    #[test]
    fn wildcards_in_names_are_escaped_not_expanded() {
        let f = fp("/repo", vec![entry("/repo/we[ird]/data", true)]);
        let rules = f.filter_rules();
        assert!(
            rules.iter().any(|r| r == "+ /we\\[ird]/"),
            "unescaped brackets would void the include: {rules:?}"
        );
    }

    #[test]
    fn missing_paths_are_extracted_from_compose_prose() {
        let boot = Boot::at("/b");
        let stderr = "env file /b/Users/me/repo/missing.env not found: stat \
                      /b/Users/me/repo/missing.env: no such file or directory";
        assert_eq!(
            missing_local_paths(stderr, &boot),
            vec![PathBuf::from("/Users/me/repo/missing.env")]
        );
        let stderr = "open /b/Users/me/shared/inc.yaml: no such file or directory";
        assert_eq!(
            missing_local_paths(stderr, &boot),
            vec![PathBuf::from("/Users/me/shared/inc.yaml")]
        );
    }

    #[test]
    fn the_reason_a_path_travels_outlives_the_collapse() {
        let mut ctx_a = entry("/repo", true);
        ctx_a.why = Why::Build;
        let mut ctx_b = entry("/repo", true);
        ctx_b.why = Why::Build;
        ctx_b.service = "second".into();
        let mut mount = entry("/repo/app-core-be/listeners.yml", false);
        mount.why = Why::Volume;
        let compose_file = entry("/repo/compose.yaml", false);
        let entries = vec![ctx_a, ctx_b, mount, compose_file];

        let dockerfiles = BTreeMap::from([(
            PathBuf::from("/repo"),
            PathBuf::from("/repo/vendor/Dockerfile"),
        )]);
        let contexts = build_contexts(&entries, &dockerfiles);
        let pinned = pinned_paths(&entries, &BTreeMap::new());

        assert_eq!(
            contexts,
            vec![BuildContext {
                root: PathBuf::from("/repo"),
                dockerfile: Some(PathBuf::from("/repo/vendor/Dockerfile")),
            }]
        );
        assert_eq!(
            pinned,
            vec![
                PathBuf::from("/repo/app-core-be/listeners.yml"),
                PathBuf::from("/repo/compose.yaml"),
            ]
        );

        let collapsed = drop_contained(entries);
        assert!(
            collapsed
                .iter()
                .all(|e| e.local == Path::new("/repo") && e.why == Why::Build),
            "every entry is now the anchor itself, labelled build: {:?}",
            collapsed.iter().map(|e| &e.local).collect::<Vec<_>>()
        );
    }

    #[test]
    fn additional_build_contexts_enter_the_footprint_and_remote_ones_do_not() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        for dir in ["api", "libs/build-cache", "../shared"] {
            std::fs::create_dir_all(repo.join(dir)).unwrap();
        }
        std::fs::write(repo.join("api/Dockerfile"), "FROM scratch\n").unwrap();
        std::fs::write(repo.join("libs/.dockerignore"), "build-cache\n").unwrap();
        std::fs::write(repo.join(".dockerignore"), "libs\nnotes\n").unwrap();
        let shared = tmp.path().join("shared");
        let boot = Boot::at("/b");
        let on_boot = |p: &Path| format!("/b{}", p.display());
        let model = compose::parse_model(
            &serde_json::json!({"services": {"api": {"build": {
                "context": on_boot(&repo.join("api")),
                "dockerfile": "Dockerfile",
                "additional_contexts": {
                    "libs": on_boot(&repo.join("libs")),
                    "shared": on_boot(&shared),
                    "root": on_boot(&repo),
                    "server": "/srv/elsewhere",
                    "img": "docker-image://alpine:3.20",
                    "stage": "target:base",
                    "svc": "service:db",
                    "web": "https://github.com/docker/buildx.git",
                }
            }}}})
            .to_string(),
        )
        .unwrap();
        let (mut entries, mut server_refs) = (Vec::new(), Vec::new());
        model_entries(&model, &boot, &mut entries, &mut server_refs);

        let mut builds: Vec<PathBuf> = entries
            .iter()
            .inspect(|e| assert!(e.why == Why::Build && e.is_dir && e.exists))
            .map(|e| e.local.clone())
            .collect();
        builds.sort();
        assert_eq!(
            builds,
            [
                repo.clone(),
                repo.join("api"),
                repo.join("libs"),
                shared.clone()
            ]
        );
        assert_eq!(
            server_refs
                .iter()
                .map(|r| r.source.as_str())
                .collect::<Vec<_>>(),
            ["/srv/elsewhere"],
            "only an absolute path compose did not resolve here is the server's"
        );

        let contexts = model_contexts(&entries, &model, &boot);
        assert_eq!(
            contexts
                .iter()
                .map(|c| (c.root.clone(), c.dockerfile.clone()))
                .collect::<Vec<_>>(),
            [
                (repo.clone(), None),
                (repo.join("api"), Some(repo.join("api/Dockerfile"))),
                (repo.join("libs"), None),
                (shared.clone(), None),
            ]
        );
        let filter = BuildFilter::new(
            &contexts,
            &pinned_paths(&entries, &own_contexts(&model, &boot)),
        );
        use crate::dockerignore::Verdict;
        assert_eq!(
            filter.verdict(&repo.join("libs/util.rs"), false),
            Verdict::Keep,
            "the root's file drops libs, but the named context reads it"
        );
        assert!(matches!(
            filter.verdict(&repo.join("libs/build-cache"), true),
            Verdict::Drop { .. }
        ));
        assert!(matches!(
            filter.verdict(&repo.join("notes"), true),
            Verdict::Drop { .. }
        ));
        assert_eq!(
            filter.verdict(&repo.join("api/main.rs"), false),
            Verdict::Keep
        );

        let collapsed = drop_contained(entries);
        assert_eq!(
            collapsed
                .iter()
                .map(|e| e.local.clone())
                .collect::<Vec<_>>(),
            [repo, shared],
            "the containing context swallows the ones inside it"
        );
    }

    #[test]
    fn a_named_context_is_not_narrowed_by_another_builds_dockerfile_ignore() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join("api")).unwrap();
        std::fs::create_dir_all(repo.join("web")).unwrap();
        std::fs::write(repo.join("api/Dockerfile"), "FROM scratch\n").unwrap();
        std::fs::write(repo.join("api/Dockerfile.dockerignore"), "assets\ncache\n").unwrap();
        std::fs::write(repo.join(".dockerignore"), "cache\n").unwrap();
        let boot = Boot::at("/b");
        let on_boot = |p: &Path| format!("/b{}", p.display());
        let model = compose::parse_model(
            &serde_json::json!({"services": {
                "api": {"build": {"context": on_boot(&repo), "dockerfile": "api/Dockerfile"}},
                "web": {"build": {
                    "context": on_boot(&repo.join("web")),
                    "additional_contexts": {"repo": on_boot(&repo)}
                }}
            }})
            .to_string(),
        )
        .unwrap();
        let (mut entries, mut server_refs) = (Vec::new(), Vec::new());
        model_entries(&model, &boot, &mut entries, &mut server_refs);
        let contexts = model_contexts(&entries, &model, &boot);
        assert_eq!(
            contexts
                .iter()
                .map(|c| (c.root.clone(), c.dockerfile.clone()))
                .collect::<Vec<_>>(),
            [
                (repo.clone(), None),
                (repo.clone(), Some(repo.join("api/Dockerfile"))),
                (repo.join("web"), Some(repo.join("web/Dockerfile"))),
            ]
        );
        let filter = BuildFilter::new(
            &contexts,
            &pinned_paths(&entries, &own_contexts(&model, &boot)),
        );
        use crate::dockerignore::Verdict;
        assert_eq!(
            filter.verdict(&repo.join("assets"), true),
            Verdict::Keep,
            "only api's Dockerfile ignore drops it, and web reads the repo"
        );
        assert!(
            matches!(
                filter.verdict(&repo.join("cache"), true),
                Verdict::Drop { .. }
            ),
            "both builds drop it"
        );
    }

    #[test]
    fn develop_watch_paths_travel_and_only_their_own_build_narrows_them() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let shared = tmp.path().join("shared");
        for dir in [
            "web/src",
            "web/public",
            "web/node_modules/left-pad",
            "api/fixtures",
            "api/cache",
            "hooks",
        ] {
            std::fs::create_dir_all(repo.join(dir)).unwrap();
        }
        std::fs::create_dir_all(shared.join("conf")).unwrap();
        std::fs::write(repo.join("web/src/app.js"), "x").unwrap();
        std::fs::write(repo.join("web/node_modules/left-pad/i.js"), "x").unwrap();
        std::fs::write(repo.join("web/.dockerignore"), "node_modules\n").unwrap();
        std::fs::write(repo.join("api/.dockerignore"), "fixtures\ncache\n").unwrap();
        std::fs::write(repo.join("api/fixtures/seed.sql"), "x").unwrap();
        std::fs::write(repo.join("hooks/post.sh"), "x").unwrap();
        std::fs::write(shared.join("conf/app.toml"), "x").unwrap();
        let boot = Boot {
            abs: "/b".into(),
            resolved: "/rb".into(),
        };
        let on_boot = |p: &Path| format!("/b{}", p.display());
        let resolved = |p: &Path| format!("/rb{}", p.display());
        let watch =
            |action: &str, p: &Path| serde_json::json!({"action": action, "path": resolved(p)});
        let model_json = serde_json::json!({"services": {
            "web": {
                "build": {"context": on_boot(&repo.join("web"))},
                "volumes": [{"type": "bind", "source": on_boot(&repo.join("web/public")), "target": "/p"}],
                "develop": {"watch": [
                    watch("sync", &repo.join("web/src")),
                    watch("rebuild", &repo.join("web")),
                    watch("rebuild", &repo.join("web/package.json")),
                    watch("sync", &repo.join("web/public")),
                    watch("sync+restart", &shared.join("conf")),
                    {"action": "restart", "path": "/srv/abs"},
                ]}
            },
            "api": {"build": {"context": on_boot(&repo.join("api"))}},
            "seeder": {"image": "postgres", "develop": {"watch": [
                watch("sync", &repo.join("api/fixtures")),
                watch("sync+exec", &repo.join("hooks")),
            ]}}
        }})
        .to_string();
        let model = compose::parse_model(&model_json).unwrap();
        let f = assemble(&model, &boot, &model_json, Vec::new());

        assert_eq!(
            f.server_refs
                .iter()
                .map(|r| (r.source.as_str(), r.why))
                .collect::<Vec<_>>(),
            [("/srv/abs", Why::Watch)],
            "an absolute watch path compose did not resolve here is the server's"
        );
        let watched: BTreeSet<(PathBuf, bool, bool)> = {
            let (mut e, mut s) = (Vec::new(), Vec::new());
            model_entries(&model, &boot, &mut e, &mut s);
            e.into_iter()
                .filter(|e| e.why == Why::Watch)
                .inspect(|e| assert!(!e.writable))
                .map(|e| (e.local, e.is_dir, e.exists))
                .collect()
        };
        assert_eq!(
            watched,
            BTreeSet::from([
                (repo.join("web/src"), true, true),
                (repo.join("web"), true, true),
                (repo.join("web/package.json"), false, false),
                (repo.join("web/public"), true, true),
                (shared.join("conf"), true, true),
                (repo.join("api/fixtures"), true, true),
                (repo.join("hooks"), true, true),
            ])
        );

        assert_eq!(f.anchor, tmp.path());
        assert_eq!(
            f.sync_dirs(),
            [
                repo.join("api"),
                repo.join("hooks"),
                repo.join("web"),
                shared.join("conf"),
            ]
        );
        assert_eq!(
            f.watch_dirs(),
            [
                repo.join("api"),
                repo.join("hooks"),
                repo.join("web"),
                shared.join("conf"),
            ]
        );
        assert!(f.filter_rules().iter().any(|r| r == "+ /shared/conf/***"));

        assert_eq!(
            f.pinned,
            [
                repo.join("api/fixtures"),
                repo.join("hooks"),
                repo.join("web/public"),
                shared.join("conf"),
            ]
        );
        use crate::dockerignore::Verdict;
        let filter = f.build_filter();
        assert_eq!(
            filter.verdict(&repo.join("api/fixtures/seed.sql"), false),
            Verdict::Keep,
            "api's .dockerignore must not eat what the seeder watches"
        );
        assert!(
            matches!(
                filter.verdict(&repo.join("api/cache"), true),
                Verdict::Drop { .. }
            ),
            "…while it still narrows the rest of api's context"
        );
        assert!(
            matches!(
                filter.verdict(&repo.join("web/node_modules"), true),
                Verdict::Drop { .. }
            ),
            "`rebuild` on its own context root leaves that context's .dockerignore in charge"
        );
        assert_eq!(
            filter.verdict(&repo.join("web/src/app.js"), false),
            Verdict::Keep
        );
    }

    #[test]
    fn a_watch_path_outside_its_own_build_is_pinned_whole() {
        let mut around = entry("/repo", true);
        around.why = Why::Watch;
        around.service = "web".into();
        let mut inside = entry("/repo/web/src", true);
        inside.why = Why::Watch;
        inside.service = "web".into();
        let mut other = entry("/repo/web/src", true);
        other.why = Why::Watch;
        other.service = "seeder".into();
        let own = BTreeMap::from([("web".to_string(), PathBuf::from("/repo/web"))]);
        assert_eq!(
            pinned_paths(&[around.clone(), inside.clone()], &own),
            [PathBuf::from("/repo")]
        );
        assert_eq!(pinned_paths(&[inside.clone()], &own), Vec::<PathBuf>::new());
        assert_eq!(
            pinned_paths(&[other], &own),
            [PathBuf::from("/repo/web/src")],
            "another service's context is not the watcher's own"
        );
        assert_eq!(
            pinned_paths(&[inside], &BTreeMap::new()),
            [PathBuf::from("/repo/web/src")],
            "a service without a build has no ignore file compose consults"
        );
    }

    #[test]
    fn the_resolved_bootstrap_root_follows_composes_first_symlink_rule() {
        let tmp = tempfile::tempdir().unwrap();
        // The tempdir may sit under a symlink (`/var` on macOS); start from its
        // physical path so the first link is ours.
        let base = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(base.join("real/inner-real/boot")).unwrap();
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        std::os::unix::fs::symlink(base.join("real/inner-real"), base.join("real/inner-link"))
            .unwrap();
        let run = |dir: &Path| {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!(
                    "cd {} && {RESOLVED_ROOT}",
                    sh_quote(&dir.to_string_lossy())
                ))
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout)
                .unwrap()
                .trim_end()
                .to_string()
        };
        assert_eq!(
            run(&base.join("link/inner-link/boot")),
            format!("{}/inner-link/boot", base.join("real").display())
        );
        assert_eq!(
            run(&base.join("real/inner-real/boot")),
            format!("{}", base.join("real/inner-real/boot").display()),
            "no symlink: the logical path itself"
        );
        assert_eq!(
            split_markers("==ULAK:root==\n/b\n==ULAK:resolved==\n/rb\n==ULAK:model==\n{}"),
            ("\n/b\n", "\n/rb\n", "\n{}")
        );
    }

    #[test]
    fn contained_entries_are_dropped_but_siblings_kept() {
        let kept = drop_contained(vec![
            entry("/repo/app", true),
            entry("/repo/app/Dockerfile", false),
            entry("/repo/apps-other/x", false),
        ]);
        let paths: Vec<_> = kept.iter().map(|e| e.local.display().to_string()).collect();
        assert_eq!(paths, vec!["/repo/app", "/repo/apps-other/x"]);
    }
}
