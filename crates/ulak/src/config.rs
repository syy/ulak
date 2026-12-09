//! Three-layer TOML configuration, merged by hand (~no framework):
//!
//!   1. global    ~/.config/ulak/config.toml — machine defaults
//!   2. project   <root>/ulak.toml           — project settings
//!   3. local     <root>/ulak.local.toml     — optional local overrides
//!
//! Later layers override earlier ones, field by field. Above the files sit
//! the `ULAK_*` variables (`ENV_VARS`), and above those, for `host` alone,
//! the root `--host` flag (`host_flag`):
//!
//!   --host  >  ULAK_HOST  >  ulak.local.toml  >  ulak.toml  >  global
//!
//! The flag is typed for one command, so it outranks every standing answer,
//! the way Docker's own flags outrank its environment. It is validated by the
//! same rule as every other host (`ssh_dest_rule`), refused in its own words,
//! and reported by `ulak config` as won by `--host`. It is still a layer of
//! the cascade, not a route: a declared stack's pin outranks it as it
//! outranks a `host` edit, and `management::adopt` refuses the pair when they
//! disagree rather than silently addressing the other server.
//!
//! A `[profiles.<name>]` table is a named server: a host and the few
//! settings that belong to one (`RawProfile`). Profiles merge field by
//! field across the three files like every other key, and one is applied
//! only when `--server-profile` or `ULAK_PROFILE` selects it
//! (`select_profile`), as a layer over the files and under the variables:
//!
//!   --host  >  ULAK_*  >  selected profile  >  local  >  project  >  global
//!
//! A profile is a bundle of standing answers chosen by name, not a route,
//! so a variable or `--host` that names one key still wins that key. The
//! one exception is a profile's host: its `sync` and `forward` settings
//! belong to the server it names, so when `--host` or `ULAK_HOST` sends
//! the command to ANOTHER server, a typed `--server-profile` is refused and
//! an exported `ULAK_PROFILE` is set aside whole (`load_layers_with`), the
//! way a declared stack's pin sets aside a profile naming another server
//! (`load_layers_for_stack`). `ulak config` reports the layers as merged. The
//! flag is not `--profile`, which is Docker Compose's root global and is
//! already re-emitted in every rendered and declared invocation. A name no
//! layer defines is kept in `Resolved::profile` and refused by
//! `load_layers` with the names that exist; `ulak config` reports it. The
//! background service reads files alone, so no profile applies there.
//!
//! Lists replace
//! (they do not append) — "sonraki katman ezer". The `[forward] remap`
//! table follows the same rule: a layer that sets it replaces the whole
//! map, so a checkout's `ulak.local.toml` can clear a project's remap with
//! `remap = {}` instead of inheriting entries it cannot see. `[forward]
//! extra` and `[forward] reverse` are lists and replace the same way.
//!
//! The two port lists share one spelling, `BIND:TARGET` — the number you
//! connect to first, the number it reaches second, the order `ssh -L`,
//! `ssh -R` and Docker's `ports:` already use. So `extra` reads
//! `LOCAL:SERVER` and `reverse` reads `SERVER:LOCAL`, and a bare `PORT`
//! means the same number on both ends. `remap` is a table keyed by the
//! server's port, which is why `ULAK_FORWARD_REMAP` reads `SERVER:LOCAL`
//! even for the direction `extra` spells `LOCAL:SERVER`.
//!
//! GLOBAL means this LAYER — the file that belongs to this machine rather
//! than to a checkout. Docker's own globals, the argv words typed before a
//! subcommand (`-f`, `-p`, `--project-directory`), keep that name in
//! `invocation` and `cli` and are a different thing entirely. The two never
//! share an identifier: this concept is always spelled `global_config_*`
//! or carries the layer label, and the argv one is always plain `globals`.
//! The layer was called "personal" until the word appeared in user-facing
//! output beside `init`'s own "your global config" — one thing had two
//! names, and the file is the machine's, not a person's.
//!
//! The merged `[workspace] namespace` is resolved here too. When none is
//! configured, one stable client namespace is minted under the local state
//! root. It belongs to transported bytes only: Docker's project identity
//! remains Docker's own answer and is never prefixed with this value.
//!
//! A lifecycle consumer is the one exception to asking current inputs what a
//! project is called: the background service and Ulak's root management
//! commands may already name a declared stack. `pin_existing_stack` records
//! that historical `StackPin` — the daemon AND the Compose identity — beside
//! the merged config, never over it, and `compose_model_project_name` is the
//! single answer footprint resolution uses for `-p` and its cache key.
//! Ordinary Docker invocations and undeclared foreground commands have no
//! historical pin, so Compose's own `.env` / top-level `name:` / directory
//! cascade remains authoritative.
//!
//! `Project::destination()` is where the pin and the cascade meet, and it is
//! the only place. The pin wins — a `host` edit must not move a running
//! stack's background job to another daemon — but the answer it displaced
//! travels with it as `DestinationDrift`. The pin used to be written INTO
//! `config.host`, and a checkout whose server had been destroyed and replaced
//! then had two answers with no way to say so: `ulak config` printed the new
//! host while `doctor`, `status`, `sync` and `clean` in the same directory
//! timed out against the old one. Routing reads `dest`; reports read `drift`
//! and name both servers.
//!
//! `host` is the one answer that needs no checkout: the global file, a
//! selected profile, the variables and `--host` can all give it. So a
//! daemon command that only reads (`catalog::only_reads`) is answered
//! outside every workspace too (`server_dest`), and nothing that names a
//! remote workspace — the namespace, a `WorkspaceKey` — is derived there
//! from the directory someone happens to stand in. Everything that
//! changes the server, and every route that syncs, still requires the
//! boundary: a host from a layer above the checkout is not a project's
//! choice of where to remove things
//! (`Workspace::locate`).
//!
//! The project and local layers live at the config home itself
//! (`<root>/ulak.toml`, `<root>/ulak.local.toml`). A file under
//! `<root>/.config/` is where Ulak's own global template once said they
//! lived, and this Ulak never reads it; `misplaced_layers` names such files
//! so `ulak config` can say that an edit there changes nothing.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::invocation::Invocation;
use crate::ui::{self, fail};

pub const PROJECT_CONFIG: &str = "ulak.toml";
pub const LOCAL_CONFIG: &str = "ulak.local.toml";

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLayer {
    host: Option<String>,
    workspace: Option<RawWorkspace>,
    sync: Option<RawSync>,
    forward: Option<RawForward>,
    service: Option<RawService>,
    profiles: Option<Profiles>,
}

// Server settings only: `deny_unknown_fields` refuses checkout or machine settings here.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfile {
    host: Option<String>,
    sync: Option<RawProfileSync>,
    forward: Option<RawProfileForward>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfileSync {
    max_delete: Option<DeleteBudget>,
    no_history: Option<NoHistory>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfileForward {
    auto: Option<bool>,
}

#[derive(Debug, Default)]
struct Profiles(BTreeMap<String, RawProfile>);

impl<'de> Deserialize<'de> for Profiles {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let raw = BTreeMap::<String, RawProfile>::deserialize(d)?;
        if let Some(bad) = raw.keys().find(|name| !profile_name_is_valid(name)) {
            return Err(serde::de::Error::custom(format!(
                "profiles: `{bad}` is not a profile name — use 1-48 ASCII letters, digits, '-' or '_', starting with a letter or digit, such as [profiles.gpu]"
            )));
        }
        Ok(Profiles(raw))
    }
}

fn profile_name_is_valid(raw: &str) -> bool {
    let mut chars = raw.chars();
    raw.len() <= 48
        && chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Sourced<T> {
    pub value: T,
    pub from: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ProfileCfg {
    pub host: Option<Sourced<String>>,
    pub max_delete: Option<Sourced<DeleteBudget>>,
    pub no_history: Option<Sourced<NoHistory>>,
    pub forward_auto: Option<Sourced<bool>>,
}

impl ProfileCfg {
    fn merge(&mut self, raw: RawProfile, from: &Path) {
        fn at<T>(value: T, from: &Path) -> Sourced<T> {
            Sourced {
                value,
                from: from.to_path_buf(),
            }
        }
        if let Some(v) = raw.host {
            self.host = Some(at(v, from));
        }
        if let Some(sync) = raw.sync {
            if let Some(v) = sync.max_delete {
                self.max_delete = Some(at(v, from));
            }
            if let Some(v) = sync.no_history {
                self.no_history = Some(at(v, from));
            }
        }
        if let Some(v) = raw.forward.and_then(|f| f.auto) {
            self.forward_auto = Some(at(v, from));
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActiveProfile {
    pub name: String,
    pub(crate) from: Source,
}

impl ProfileCfg {
    pub(crate) fn host(&self) -> Option<&str> {
        self.host.as_ref().map(|h| h.value.as_str())
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWorkspace {
    namespace: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSync {
    exclude: Option<Vec<String>>,
    include: Option<Vec<String>>,
    protect: Option<Vec<String>>,
    max_delete: Option<DeleteBudget>,
    no_history: Option<NoHistory>,
}

/// A file differing on both ends with no recorded common content: `Send` this machine's copy or
/// `Hold` both. Files with a record keep the conflict rule (`baseline.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NoHistory {
    Send,
    Hold,
}

impl std::fmt::Display for NoHistory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            NoHistory::Send => "send",
            NoHistory::Hold => "hold",
        })
    }
}

impl std::str::FromStr for NoHistory {
    type Err = ();
    fn from_str(raw: &str) -> std::result::Result<Self, ()> {
        match raw.trim() {
            "send" => Ok(NoHistory::Send),
            "hold" => Ok(NoHistory::Hold),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteBudget {
    Limit(u64),
    Unlimited,
}

impl DeleteBudget {
    pub fn allows(self, count: usize) -> bool {
        match self {
            DeleteBudget::Unlimited => true,
            DeleteBudget::Limit(n) => count as u64 <= n,
        }
    }

    pub fn is_unlimited(self) -> bool {
        self == DeleteBudget::Unlimited
    }
}

pub const UNLIMITED: &str = "unlimited";

impl std::fmt::Display for DeleteBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeleteBudget::Unlimited => f.write_str(UNLIMITED),
            DeleteBudget::Limit(n) => write!(f, "{n}"),
        }
    }
}

impl std::str::FromStr for DeleteBudget {
    type Err = ();

    fn from_str(s: &str) -> std::result::Result<Self, ()> {
        if s == UNLIMITED {
            return Ok(DeleteBudget::Unlimited);
        }
        s.parse().map(DeleteBudget::Limit).map_err(|_| ())
    }
}

impl<'de> Deserialize<'de> for DeleteBudget {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Budget;
        impl serde::de::Visitor<'_> for Budget {
            type Value = DeleteBudget;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                write!(f, "a whole number of deletions, or \"{UNLIMITED}\"")
            }

            fn visit_u64<E: serde::de::Error>(
                self,
                v: u64,
            ) -> std::result::Result<DeleteBudget, E> {
                Ok(DeleteBudget::Limit(v))
            }

            fn visit_i64<E: serde::de::Error>(
                self,
                v: i64,
            ) -> std::result::Result<DeleteBudget, E> {
                u64::try_from(v)
                    .map(DeleteBudget::Limit)
                    .map_err(|_| E::invalid_value(serde::de::Unexpected::Signed(v), &self))
            }

            fn visit_str<E: serde::de::Error>(
                self,
                v: &str,
            ) -> std::result::Result<DeleteBudget, E> {
                v.parse()
                    .map_err(|()| E::invalid_value(serde::de::Unexpected::Str(v), &self))
            }
        }
        d.deserialize_any(Budget)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawForward {
    auto: Option<bool>,
    remap: Option<Remap>,
    extra: Option<Extra>,
    reverse: Option<Reverse>,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Remap(BTreeMap<u16, u16>);

impl<'de> Deserialize<'de> for Remap {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let raw = BTreeMap::<String, i64>::deserialize(d)?;
        remap_from(raw.iter().map(|(k, v)| (k.as_str(), v.to_string())))
            .map(Remap)
            .map_err(serde::de::Error::custom)
    }
}

fn remap_from<'a>(
    pairs: impl IntoIterator<Item = (&'a str, String)>,
) -> std::result::Result<BTreeMap<u16, u16>, String> {
    let mut map = BTreeMap::new();
    let mut taken: BTreeMap<u16, u16> = BTreeMap::new();
    for (remote, local) in pairs {
        let remote_port = port_number(remote).ok_or_else(|| {
            format!(
                "forward.remap: `{remote}` is not a server port — use a published port number from 1 to 65535, such as \"5432\""
            )
        })?;
        let local_port = port_number(&local).ok_or_else(|| {
            format!(
                "forward.remap: server port {remote_port} maps to `{local}`, which is not a local port — use a number from 1 to 65535"
            )
        })?;
        if let Some(other) = taken.insert(local_port, remote_port)
            && other != remote_port
        {
            let (a, b) = (other.min(remote_port), other.max(remote_port));
            return Err(format!(
                "forward.remap: server ports {a} and {b} both map to local port {local_port} — only one tunnel can bind it; give one of them another local port"
            ));
        }
        if map.insert(remote_port, local_port).is_some() {
            return Err(format!(
                "forward.remap: server port {remote_port} is mapped twice — keep one entry"
            ));
        }
    }
    Ok(map)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExtraPort {
    pub local: Option<u16>,
    pub remote: u16,
}

impl ExtraPort {
    fn bind(self) -> u16 {
        self.local.unwrap_or(self.remote)
    }
}

impl std::fmt::Display for ExtraPort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.local {
            Some(local) => write!(f, "{local}:{}", self.remote),
            None => write!(f, "{}", self.remote),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ReversePort {
    pub remote: u16,
    pub local: u16,
}

impl std::fmt::Display for ReversePort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.remote == self.local {
            write!(f, "{}", self.remote)
        } else {
            write!(f, "{}:{}", self.remote, self.local)
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawPortEntry {
    Number(i64),
    Text(String),
}

impl RawPortEntry {
    fn text(&self) -> String {
        match self {
            RawPortEntry::Number(n) => n.to_string(),
            RawPortEntry::Text(t) => t.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Extra(Vec<ExtraPort>);

impl<'de> Deserialize<'de> for Extra {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let raw = Vec::<RawPortEntry>::deserialize(d)?;
        extra_from(raw.iter().map(RawPortEntry::text))
            .map(Extra)
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Reverse(Vec<ReversePort>);

impl<'de> Deserialize<'de> for Reverse {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let raw = Vec::<RawPortEntry>::deserialize(d)?;
        reverse_from(raw.iter().map(RawPortEntry::text))
            .map(Reverse)
            .map_err(serde::de::Error::custom)
    }
}

fn port_spec(key: &str, raw: &str) -> std::result::Result<(u16, Option<u16>), String> {
    let example = match key {
        "forward.extra" => "\"8080\" or \"18080:8080\" (LOCAL:SERVER)",
        _ => "\"9003\" or \"19003:9003\" (SERVER:LOCAL)",
    };
    let bad = |why: &str| format!("{key}: `{raw}` {why} — write {example}");
    let parts: Vec<&str> = raw.split(':').collect();
    match parts.as_slice() {
        [one] => port_number(one)
            .map(|p| (p, None))
            .ok_or_else(|| bad("is not a port from 1 to 65535")),
        [bind, target] => match (port_number(bind), port_number(target)) {
            (Some(b), Some(t)) => Ok((b, Some(t))),
            _ => Err(bad("is not two ports from 1 to 65535")),
        },
        _ => Err(bad(
            "names an address — Ulak always binds 127.0.0.1, so give only ports",
        )),
    }
}

fn extra_from(
    entries: impl IntoIterator<Item = String>,
) -> std::result::Result<Vec<ExtraPort>, String> {
    let mut by_bind: BTreeMap<u16, ExtraPort> = BTreeMap::new();
    for raw in entries {
        let port = match port_spec("forward.extra", &raw)? {
            (remote, None) => ExtraPort {
                local: None,
                remote,
            },
            (local, Some(remote)) => ExtraPort {
                local: Some(local),
                remote,
            },
        };
        if let Some(other) = by_bind.insert(port.bind(), port) {
            return Err(if other.remote == port.remote {
                format!(
                    "forward.extra: local port {} is listed twice — keep one entry",
                    port.bind()
                )
            } else {
                format!(
                    "forward.extra: `{other}` and `{port}` both bind local port {} — only one tunnel can hold it; give one of them another local port",
                    port.bind()
                )
            });
        }
    }
    Ok(by_bind.into_values().collect())
}

fn reverse_from(
    entries: impl IntoIterator<Item = String>,
) -> std::result::Result<Vec<ReversePort>, String> {
    let mut by_remote: BTreeMap<u16, ReversePort> = BTreeMap::new();
    for raw in entries {
        let (remote, local) = port_spec("forward.reverse", &raw)?;
        let port = ReversePort {
            remote,
            local: local.unwrap_or(remote),
        };
        if let Some(other) = by_remote.insert(remote, port) {
            return Err(if other == port {
                format!("forward.reverse: server port {remote} is listed twice — keep one entry")
            } else {
                format!(
                    "forward.reverse: `{other}` and `{port}` both bind server port {remote} — only one tunnel can hold it; give one of them another server port"
                )
            });
        }
    }
    Ok(by_remote.into_values().collect())
}

fn port_number(raw: &str) -> Option<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u16>().ok().filter(|p| *p != 0)
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawService {
    auto: Option<bool>,
    notify: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub host: Option<String>,
    pub workspace: WorkspaceCfg,
    pub sync: SyncCfg,
    pub forward: ForwardCfg,
    pub service: ServiceCfg,
    pub(crate) profiles: BTreeMap<String, ProfileCfg>,
    pub profile: Option<ActiveProfile>,
}

#[derive(Debug, Clone, Default)]
pub struct WorkspaceCfg {
    pub namespace: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SyncCfg {
    pub exclude: Vec<String>,
    pub include: Vec<String>,
    pub protect: Vec<String>,
    pub max_delete: DeleteBudget,
    pub no_history: NoHistory,
}

#[derive(Debug, Clone)]
pub struct ForwardCfg {
    pub auto: bool,
    pub remap: BTreeMap<u16, u16>,
    pub extra: Vec<ExtraPort>,
    pub reverse: Vec<ReversePort>,
}

#[derive(Debug, Clone)]
pub struct ServiceCfg {
    pub auto: bool,
    /// Parsed but unread: removing it would make `deny_unknown_fields` reject existing configs.
    pub notify: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            host: None,
            workspace: WorkspaceCfg::default(),
            sync: SyncCfg {
                exclude: vec![],
                // Optional env files are not footprint entries; `.dockerignore` often lists `.env`.
                include: vec![".env".into()],
                protect: vec![],
                max_delete: DeleteBudget::Limit(25),
                no_history: NoHistory::Send,
            },
            forward: ForwardCfg {
                auto: true,
                remap: BTreeMap::new(),
                extra: Vec::new(),
                reverse: Vec::new(),
            },
            service: ServiceCfg {
                auto: true,
                notify: true,
            },
            profiles: BTreeMap::new(),
            profile: None,
        }
    }
}

impl Config {
    fn apply(&mut self, layer: RawLayer, global: bool, from: &Path, won: &mut Won) {
        if layer.host.is_some() {
            self.host = layer.host;
            won.set("host", from);
        }
        if let Some(workspace) = layer.workspace
            && workspace.namespace.is_some()
        {
            self.workspace.namespace = workspace.namespace;
            won.set("workspace.namespace", from);
        }
        if let Some(sync) = layer.sync {
            if let Some(v) = sync.exclude {
                self.sync.exclude = v;
                won.set("sync.exclude", from);
            }
            if let Some(v) = sync.include {
                self.sync.include = v;
                won.set("sync.include", from);
            }
            if let Some(v) = sync.protect {
                self.sync.protect = v;
                won.set("sync.protect", from);
            }
            if let Some(v) = sync.max_delete {
                self.sync.max_delete = v;
                won.set("sync.max_delete", from);
            }
            if let Some(v) = sync.no_history {
                self.sync.no_history = v;
                won.set("sync.no_history", from);
            }
        }
        if let Some(forward) = layer.forward {
            if let Some(auto) = forward.auto {
                self.forward.auto = auto;
                won.set("forward.auto", from);
            }
            // The whole map, like a list, so a checkout can drop a project's remap.
            if let Some(Remap(map)) = forward.remap {
                self.forward.remap = map;
                won.set("forward.remap", from);
            }
            if let Some(Extra(ports)) = forward.extra {
                self.forward.extra = ports;
                won.set("forward.extra", from);
            }
            if let Some(Reverse(ports)) = forward.reverse {
                self.forward.reverse = ports;
                won.set("forward.reverse", from);
            }
        }
        if let Some(Profiles(profiles)) = layer.profiles {
            for (name, raw) in profiles {
                self.profiles.entry(name).or_default().merge(raw, from);
            }
        }
        if let Some(service) = layer.service {
            if global {
                if let Some(v) = service.auto {
                    self.service.auto = v;
                    won.set("service.auto", from);
                }
                if let Some(v) = service.notify {
                    self.service.notify = v;
                }
            } else {
                ui::warn(&format!(
                    "[service] in {} is ignored — it is only read from your global config",
                    from.display()
                ));
                if let Some(global_path) = global_config_path() {
                    ui::dim(&format!("move it to {}", global_path.display()));
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspaceKey {
    namespace: String,
    id: String,
}

impl WorkspaceKey {
    fn resolve(config: &Config, identity_path: &Path) -> Result<WorkspaceKey> {
        let namespace = match config.workspace.namespace.as_deref() {
            Some(raw) => configured_namespace(raw)?,
            None => automatic_namespace()?,
        };
        Ok(Self::from_valid_namespace(namespace, identity_path))
    }

    pub(crate) fn from_namespace(raw: &str, identity_path: &Path) -> Result<WorkspaceKey> {
        let namespace = configured_namespace(raw)?;
        Ok(Self::from_valid_namespace(namespace, identity_path))
    }

    fn from_valid_namespace(namespace: String, identity_path: &Path) -> WorkspaceKey {
        let path = identity_path.as_os_str().as_encoded_bytes();
        let mut bytes = Vec::with_capacity(namespace.len() + path.len() + 1);
        bytes.extend_from_slice(namespace.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(path);
        WorkspaceKey {
            namespace,
            id: crate::hashid::fnv1a128_hex(&bytes),
        }
    }

    pub(crate) fn namespace(&self) -> &str {
        &self.namespace
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn state_key(&self, destination: &str) -> WorkspaceStateKey {
        WorkspaceStateKey {
            workspace_id: self.id.clone(),
            destination_id: crate::hashid::fnv1a128_hex(destination.as_bytes()),
        }
    }

    fn remote_namespace_root(&self) -> String {
        format!(".ulak/workspaces/{}", self.namespace())
    }

    fn remote_workspace_root(&self) -> String {
        format!("{}/{}", self.remote_namespace_root(), self.id())
    }
}

/// Receipts are scoped per destination; the lock and manifest UUID use `WorkspaceKey` alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspaceStateKey {
    workspace_id: String,
    destination_id: String,
}

impl WorkspaceStateKey {
    pub(crate) fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    pub(crate) fn destination_id(&self) -> &str {
        &self.destination_id
    }
}

fn namespace_is_valid(raw: &str) -> bool {
    let mut chars = raw.chars();
    raw.len() <= 48
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn configured_namespace(raw: &str) -> Result<String> {
    if namespace_is_valid(raw) {
        return Ok(raw.to_string());
    }
    Err(fail!("workspace namespace {raw:?} is invalid")
        .now(
            "use 1-48 lowercase ASCII letters, digits, '-' or '_', starting with a letter or digit",
        )
        .now("set it under [workspace] as: namespace = \"my-laptop\"")
        .into_err())
}

fn automatic_namespace() -> Result<String> {
    automatic_namespace_in(&crate::invocation::state_dir_required()?)
}

fn automatic_namespace_in(state_root: &Path) -> Result<String> {
    let dir = state_root.join("client");
    crate::invocation::private_dir(&dir).map_err(|e| {
        fail!(
            "cannot create the private Ulak client state at {}: {e}",
            dir.display()
        )
        .now("check that the local state directory is writable, then retry")
        .into_err()
    })?;

    // The OS lock makes mint + rename one decision, so racing processes agree on one namespace.
    let lock_path = dir.join("namespace.lock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|e| {
            fail!(
                "cannot open the workspace namespace lock {}: {e}",
                lock_path.display()
            )
            .now("check that the local state directory is writable, then retry")
            .into_err()
        })?;
    lock.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|e| {
            fail!(
                "cannot make the workspace namespace lock private at {}: {e}",
                lock_path.display()
            )
            .now("check that the local state directory is writable, then retry")
            .into_err()
        })?;
    lock.lock().map_err(|e| {
        fail!(
            "cannot lock the workspace namespace at {}: {e}",
            lock_path.display()
        )
        .now("check the local filesystem and retry")
        .into_err()
    })?;

    let path = dir.join("namespace");
    match std::fs::read(&path) {
        Ok(bytes) => {
            let raw = String::from_utf8(bytes).map_err(|_| {
                fail!(
                    "the automatic workspace namespace at {} is not UTF-8",
                    path.display()
                )
                .now(
                    "restore its previous value, or configure the intended value under [workspace]",
                )
                .into_err()
            })?;
            if namespace_is_valid(&raw) {
                return Ok(raw);
            }
            return Err(fail!(
                "the automatic workspace namespace at {} is invalid",
                path.display()
            )
            .now("restore its previous value, or configure the intended value under [workspace]")
            .now("do not silently replace it: that would leave existing remote workspaces behind")
            .into_err());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(fail!(
                "cannot read the automatic workspace namespace at {}: {e}",
                path.display()
            )
            .now("check that the local state directory is readable, then retry")
            .into_err());
        }
    }

    let uuid = crate::hashid::uuid_v4().map_err(|e| {
        fail!("cannot create an automatic workspace namespace: {e}")
            .now("check that /dev/urandom is available, then retry")
            .into_err()
    })?;
    let namespace = format!("client-{}", uuid.replace('-', ""));
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    crate::invocation::write_private(&tmp, namespace.as_bytes()).map_err(|e| {
        fail!(
            "cannot write the automatic workspace namespace at {}: {e}",
            tmp.display()
        )
        .now("check that the local state directory is writable, then retry")
        .into_err()
    })?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        fail!(
            "cannot install the automatic workspace namespace at {}: {e}",
            path.display()
        )
        .now("check that the local state directory is writable, then retry")
        .into_err()
    })?;
    Ok(namespace)
}

/// A configured local working area, independent of Compose.
///
/// The nearest ulak config is the boundary.  It is enough to answer
/// which server Docker daemon commands target; Compose adds its
/// invocation only when the `docker compose` branch is entered. A command
/// that syncs nothing does not need the boundary at all (`server_dest`);
/// one that syncs needs this root to say which bytes are its own.
#[derive(Debug, Clone)]
pub struct Workspace {
    pub cwd: PathBuf,
    pub root: PathBuf,
    pub name: String,
    pub config: Config,
    pub(crate) workspace_key: WorkspaceKey,
}

impl Workspace {
    pub fn locate() -> Result<Workspace> {
        let cwd = canonical_cwd()?;
        let root = workspace_home(&cwd).ok_or_else(|| no_workspace(&cwd).into_err())?;
        Self::load(cwd, root, global_config_path().as_deref())
    }

    pub fn for_init() -> Result<Workspace> {
        let cwd = canonical_cwd()?;
        let root = workspace_home(&cwd).unwrap_or_else(|| cwd.clone());
        Self::load(cwd, root, global_config_path().as_deref())
    }

    fn load(cwd: PathBuf, root: PathBuf, global: Option<&Path>) -> Result<Workspace> {
        let config = load_layers(&root, global)?;
        let workspace_key = WorkspaceKey::resolve(&config, &root)?;
        let name = sanitize_name(
            root.file_name()
                .map(|s| s.to_string_lossy())
                .unwrap_or_default()
                .as_ref(),
        );
        let workspace = Workspace {
            cwd,
            root,
            name,
            config,
            workspace_key,
        };
        crate::audit::set_context(workspace.workspace_id());
        Ok(workspace)
    }

    pub fn ssh_dest(&self) -> Result<String> {
        ssh_dest(&self.config)
    }

    pub fn workspace_id(&self) -> &str {
        self.workspace_key.id()
    }

    pub fn remote_workspace_root(&self) -> String {
        self.workspace_key.remote_workspace_root()
    }

    pub fn into_project(self, anchor: PathBuf) -> Project {
        let inv = Invocation::workspace(self.cwd, self.root.clone());
        Project {
            inv,
            config_home: self.root,
            anchor,
            identity: self.name.clone(),
            stack_pin: None,
            name: self.name,
            config: self.config,
            workspace_key: self.workspace_key,
        }
    }
}

fn canonical_cwd() -> Result<PathBuf> {
    std::env::current_dir()
        .context("cannot read current directory")?
        .canonicalize()
        .context("cannot canonicalize current directory")
}

/// The refusal for a command that needs a workspace where there is none.
fn no_workspace(cwd: &Path) -> ui::Fail {
    fail!(
        "no Ulak workspace in {} or any parent directory",
        cwd.display()
    )
    .now("run: ulak init <ssh-host>")
}

/// Where the commands typed outside every workspace are recorded. No
/// checkout is involved, so a workspace's trail would be nobody's; they get
/// one of their own, as `ulak volume copy` and the service do.
const OUTSIDE_TRAIL: &str = "docker";

/// The server a daemon command that only reads addresses, from wherever
/// it is typed (`docker::Remote::open_reading`).
///
/// Inside a workspace this is the workspace's own answer, loaded exactly as
/// `Workspace::locate` loads it. Outside one it used to be a refusal, with
/// `ulak init` as the only way out — so `ULAK_HOST`, `--host` and a host in
/// the global config, none of which a checkout has to hold, reached
/// `docker compose` in a directory and not `docker ps` beside it, and a
/// read-only checkout could not take the advice at all.
///
/// Only the host is answered there. Nothing that names a remote workspace
/// is derived from the directory someone happens to stand in: no namespace
/// is minted and no `WorkspaceKey` exists, which is why the routes that
/// sync (`build`, `bake`, `run`, `create`, the policy commands) and the
/// commands that change the server still ask `Workspace::locate`.
pub fn server_dest() -> Result<String> {
    let cwd = canonical_cwd()?;
    let global = global_config_path();
    if let Some(root) = workspace_home(&cwd) {
        return Workspace::load(cwd, root, global.as_deref())?.ssh_dest();
    }
    let dest = dest_outside_in(
        &cwd,
        global.as_deref(),
        &std::env::vars().collect(),
        Typed {
            host: host_flag(),
            profile: profile_flag(),
        },
    )?;
    crate::audit::set_context(OUTSIDE_TRAIL);
    Ok(dest)
}

/// `server_dest` for a `cwd` no workspace contains, with the layers as
/// arguments. The project and local files are absent there by definition,
/// so what is left of the cascade is the global file, a selected profile,
/// the variables and `--host`.
fn dest_outside_in(
    cwd: &Path,
    global: Option<&Path>,
    env: &BTreeMap<String, String>,
    typed: Typed<'_>,
) -> Result<String> {
    let config = load_layers_with(cwd, global, env, typed)?;
    if config.host.is_none() {
        let mut err = no_workspace(cwd);
        if let Some(var) = env_var_for("host") {
            err = err.now(format!(
                "or name the server for this run: {var}=<ssh-host>, or ulak {HOST_FLAG_NAME} <ssh-host> docker …"
            ));
        }
        return Err(err.into_err());
    }
    ssh_dest(&config)
}

/// The daemon and the Compose project one declared stack already addresses.
///
/// Historical facts recorded when `up` declared the stack, not questions
/// current config or a changed Compose `name:` may answer again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StackPin {
    pub(crate) destination: String,
    pub(crate) identity: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    pub dest: String,
    pub drift: Option<DestinationDrift>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DestinationDrift {
    Configured(String),
    Unconfigured,
}

#[derive(Debug, Clone)]
pub struct Project {
    pub inv: Invocation,
    pub config_home: PathBuf,
    pub anchor: PathBuf,
    pub name: String,
    pub identity: String,
    pub(crate) stack_pin: Option<StackPin>,
    pub config: Config,
    pub(crate) workspace_key: WorkspaceKey,
}

impl Project {
    pub fn locate(argv: &[String]) -> Result<Project> {
        let inv = Invocation::capture(argv)?;
        let project = Self::load_with_global(inv, global_config_path().as_deref())?;
        crate::audit::set_context(project.workspace_id());
        Ok(project)
    }

    pub fn locate_from(inv: Invocation) -> Result<Project> {
        Self::load_with_global(inv, global_config_path().as_deref())
    }

    pub(crate) fn locate_from_pinned(
        inv: Invocation,
        workspace_key: WorkspaceKey,
        destination: &str,
    ) -> Result<Project> {
        Self::load_with_global_and_key(
            inv,
            global_config_path().as_deref(),
            Some((workspace_key, destination)),
        )
    }

    fn load_with_global(inv: Invocation, global: Option<&Path>) -> Result<Project> {
        Self::load_with_global_and_key(inv, global, None)
    }

    fn load_with_global_and_key(
        inv: Invocation,
        global: Option<&Path>,
        pinned: Option<(WorkspaceKey, &str)>,
    ) -> Result<Project> {
        let config_home = find_config_home(&inv.project_dir);
        let config = match &pinned {
            Some((_, destination)) => load_layers_for_stack(&config_home, global, destination)?,
            None => load_layers(&config_home, global)?,
        };
        let workspace_key = match pinned {
            Some((key, _)) => key,
            None => WorkspaceKey::resolve(&config, inv.workspace_identity_path())?,
        };
        // The remote directory segment, not the Compose project name; changing it moves workspaces.
        let name = sanitize_name(
            inv.project_dir
                .file_name()
                .map(|s| s.to_string_lossy())
                .unwrap_or_default()
                .as_ref(),
        );
        let anchor = inv.base_anchor();
        let identity = inv.compose_identity();
        Ok(Project {
            inv,
            config_home,
            anchor,
            name,
            identity,
            stack_pin: None,
            config,
            workspace_key,
        })
    }

    pub fn remote_rel(&self, p: &Path) -> Result<String> {
        crate::invocation::anchor_rel(&self.anchor, p).ok_or_else(|| {
            fail!(
                "{} sits outside the workspace anchor {}",
                p.display(),
                self.anchor.display()
            )
            .now("report this: it means ulak computed an anchor that does not cover the project")
            .into_err()
        })
    }

    pub fn ssh_dest(&self) -> Result<String> {
        Ok(self.destination()?.dest)
    }

    /// The one place the pin and the config cascade meet; never re-read the cascade beside a pin.
    pub fn destination(&self) -> Result<Destination> {
        let Some(pin) = &self.stack_pin else {
            return Ok(Destination {
                dest: ssh_dest(&self.config)?,
                drift: None,
            });
        };
        // Validated by `Desired::rebuild_for_stack`; revalidating would blame a TOML layer.
        Ok(Destination {
            dest: pin.destination.clone(),
            drift: drift_of(&self.config, &pin.destination)?,
        })
    }

    pub fn remote_dir(&self) -> String {
        format!("{}/{}", self.remote_workspace_root(), self.name)
    }

    pub fn workspace_namespace(&self) -> &str {
        self.workspace_key.namespace()
    }

    pub fn workspace_id(&self) -> &str {
        self.workspace_key.id()
    }

    pub(crate) fn state_key(&self, destination: &str) -> WorkspaceStateKey {
        self.workspace_key.state_key(destination)
    }

    pub fn remote_namespace_root(&self) -> String {
        self.workspace_key.remote_namespace_root()
    }

    pub fn remote_workspace_root(&self) -> String {
        self.workspace_key.remote_workspace_root()
    }

    pub fn remote_dir_shown(&self) -> String {
        format!("~/{}", self.remote_dir())
    }

    pub fn compose_identity(&self) -> String {
        self.identity.clone()
    }

    pub(crate) fn compose_model_project_name(&self) -> Option<&str> {
        self.stack_pin
            .as_ref()
            .map(|pin| pin.identity.as_str())
            .or(self.inv.project_name.as_deref())
    }

    /// `config.host` stays as merged so `destination()` can still report drift.
    pub(crate) fn pin_existing_stack(&mut self, destination: &str, identity: &str) {
        self.identity = identity.to_string();
        self.stack_pin = Some(StackPin {
            destination: destination.to_string(),
            identity: identity.to_string(),
        });
    }

    /// Widens the footprint to the recorded anchor first, so the two agree.
    pub fn adopt(&mut self, fp: &mut crate::footprint::Footprint) {
        fp.settle_anchor(self.workspace_id());
        self.anchor = fp.anchor.clone();
        self.identity = crate::compose::project_name(&self.inv, &fp.model_json);
    }

    pub fn adopt_existing_stack(&mut self, fp: &mut crate::footprint::Footprint) {
        fp.settle_anchor(self.workspace_id());
        self.anchor = fp.anchor.clone();
    }

    pub fn sync_rules(&self) -> SyncCfg {
        crate::walk::rebase(&self.config.sync, &self.inv.project_dir, &self.anchor)
    }

    pub fn remote_manifest_path(&self) -> String {
        format!("{}/manifest.json", self.remote_workspace_root())
    }
}

pub struct Bound {
    pub project: Project,
    pub ssh: crate::ssh::Ssh,
    pub dest: String,
    pub footprint: crate::footprint::Footprint,
}

pub fn bind(argv: &[String]) -> Result<Bound> {
    bind_located(Project::locate(argv)?)
}

pub(crate) fn is_projectless(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ui::Fail>()
        .is_some_and(|f| f.msg.starts_with(crate::invocation::NO_PROJECT))
}

pub(crate) fn bind_located(mut project: Project) -> Result<Bound> {
    let dest = project.ssh_dest()?;
    let ssh = crate::ssh::Ssh::new(&dest)?;
    let mut footprint = crate::footprint::resolve_cached(&project, &ssh, &dest)?;
    project.adopt(&mut footprint);
    Ok(Bound {
        project,
        ssh,
        dest,
        footprint,
    })
}

pub fn find_config_home(project_dir: &Path) -> PathBuf {
    workspace_home(project_dir).unwrap_or_else(|| project_dir.to_path_buf())
}

/// A host that is present but invalid is an error, never `Unconfigured` drift.
pub fn drift_of(config: &Config, pinned: &str) -> Result<Option<DestinationDrift>> {
    let Some(raw) = config.host.as_deref() else {
        return Ok(Some(DestinationDrift::Unconfigured));
    };
    let configured = validate_ssh_dest(raw)?;
    Ok(if configured == pinned {
        None
    } else {
        Some(DestinationDrift::Configured(configured))
    })
}

pub fn misplaced_layers(config_home: &Path) -> Vec<PathBuf> {
    [PROJECT_CONFIG, LOCAL_CONFIG]
        .iter()
        .map(|name| config_home.join(".config").join(name))
        .filter(|path| path.is_file())
        .collect()
}

pub(crate) fn workspace_home(from: &Path) -> Option<PathBuf> {
    from.ancestors()
        .find(|dir| dir.join(PROJECT_CONFIG).is_file() || dir.join(LOCAL_CONFIG).is_file())
        .map(Path::to_path_buf)
}

fn load_layers(config_home: &Path, global: Option<&Path>) -> Result<Config> {
    load_layers_with(
        config_home,
        global,
        &std::env::vars().collect(),
        Typed {
            host: host_flag(),
            profile: profile_flag(),
        },
    )
}

/// A profile moved to another server by `--host`/`ULAK_HOST` would lend it that server's sync
/// settings: a typed one is refused, an exported one set aside.
fn load_layers_with(
    config_home: &Path,
    global: Option<&Path>,
    env: &BTreeMap<String, String>,
    typed: Typed<'_>,
) -> Result<Config> {
    let resolved = resolve_layers_with(config_home, global, env, typed)?;
    for layer in &resolved.layers {
        if let LayerState::Broken(why) = &layer.state {
            return Err(anyhow::anyhow!(why.clone()));
        }
    }
    refuse_missing_profile(&resolved)?;
    let Some(selected) = resolved.profile.as_ref().filter(|s| s.found) else {
        return Ok(resolved.config);
    };
    let named = resolved
        .config
        .profiles
        .get(&selected.name)
        .and_then(ProfileCfg::host)
        .map(str::trim);
    let reached = resolved.config.host.as_deref().map(str::trim);
    let Some(named) = named.filter(|named| Some(*named) != reached) else {
        return Ok(resolved.config);
    };
    if matches!(selected.from, Source::Flag(_)) {
        return Err(profile_moved(
            &selected.name,
            named,
            reached.unwrap_or_default(),
            &resolved.won.of("host"),
        ));
    }
    resolve_without_profile(config_home, global, env, typed).map(|r| r.config)
}

fn profile_moved(name: &str, named: &str, reached: &str, mover: &Source) -> anyhow::Error {
    let mover = match mover {
        Source::Flag(flag) => format!("{flag} {}", crate::ssh::sh_quote(reached)),
        Source::Env(var) => format!("{var}={}", crate::ssh::sh_quote(reached)),
        _ => format!("the host {reached}"),
    };
    fail!("{PROFILE_FLAG_NAME} {name} names {named}, and {mover} sends this command to {reached}")
        .now(format!(
            "the profile's sync and forward settings belong to {named}; to use them there, drop {mover}"
        ))
        .now(format!(
            "to reach {reached} with its own settings, drop {PROFILE_FLAG_NAME} {name}"
        ))
        .into_err()
}

fn resolve_without_profile(
    config_home: &Path,
    global: Option<&Path>,
    env: &BTreeMap<String, String>,
    typed: Typed<'_>,
) -> Result<Resolved> {
    let mut without = env.clone();
    without.remove(PROFILE_ENV);
    resolve_layers_with(
        config_home,
        global,
        &without,
        Typed {
            host: typed.host,
            profile: None,
        },
    )
}

fn load_layers_for_stack(
    config_home: &Path,
    global: Option<&Path>,
    destination: &str,
) -> Result<Config> {
    load_layers_for_stack_in(
        config_home,
        global,
        &std::env::vars().collect(),
        Typed {
            host: host_flag(),
            profile: profile_flag(),
        },
        destination,
    )
}

fn load_layers_for_stack_in(
    config_home: &Path,
    global: Option<&Path>,
    env: &BTreeMap<String, String>,
    typed: Typed<'_>,
    destination: &str,
) -> Result<Config> {
    let resolved = resolve_layers_with(config_home, global, env, typed)?;
    for layer in &resolved.layers {
        if let LayerState::Broken(why) = &layer.state {
            return Err(anyhow::anyhow!(why.clone()));
        }
    }
    let Some(selected) = &resolved.profile else {
        return Ok(resolved.config);
    };
    if !selected.found {
        if matches!(selected.from, Source::Flag(_)) {
            refuse_missing_profile(&resolved)?;
        }
        return Ok(resolved.config);
    }
    let names = resolved
        .config
        .profiles
        .get(&selected.name)
        .and_then(ProfileCfg::host);
    if names.is_none_or(|host| host.trim() == destination) {
        return Ok(resolved.config);
    }
    resolve_without_profile(config_home, global, env, typed).map(|r| r.config)
}

pub(crate) fn resolve_layers(config_home: &Path, global: Option<&Path>) -> Result<Resolved> {
    resolve_layers_with(
        config_home,
        global,
        &std::env::vars().collect(),
        Typed {
            host: host_flag(),
            profile: profile_flag(),
        },
    )
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Typed<'a> {
    pub host: Option<&'a str>,
    pub profile: Option<&'a str>,
}

static PROFILE_FLAG: OnceLock<String> = OnceLock::new();

/// Not `--profile`: that is Docker Compose's own root global.
pub(crate) const PROFILE_FLAG_NAME: &str = "--server-profile";

pub(crate) const PROFILE_ENV: &str = "ULAK_PROFILE";

pub fn set_profile_flag(raw: &str) {
    let _ = PROFILE_FLAG.set(raw.to_string());
}

pub fn profile_flag() -> Option<&'static str> {
    PROFILE_FLAG.get().map(String::as_str)
}

fn refuse_missing_profile(resolved: &Resolved) -> Result<()> {
    match &resolved.profile {
        Some(selected) if !selected.found => Err(missing_profile(
            &selected.name,
            &selected.from,
            &resolved.config.profiles,
        )),
        _ => Ok(()),
    }
}

pub(crate) fn missing_profile(
    name: &str,
    from: &Source,
    profiles: &BTreeMap<String, ProfileCfg>,
) -> anyhow::Error {
    let asked = match from {
        Source::Env(var) => format!("{var}={name}"),
        _ => format!("{PROFILE_FLAG_NAME} {}", shown_value(name)),
    };
    let mut err = fail!("{asked} names no server profile");
    if profiles.is_empty() {
        err =
            err.now("no profiles are defined in ulak.toml, ulak.local.toml, or your global config");
    } else {
        let names = profiles.keys().cloned().collect::<Vec<_>>().join(", ");
        err = err.now(format!("pick one that is defined: {names}"));
    }
    err = err.now(format!(
        "or define it: [profiles.{}] host = \"<ssh-host>\"",
        if profile_name_is_valid(name) {
            name
        } else {
            "<name>"
        }
    ));
    if let Source::Env(var) = from {
        err = err.now(format!("or unset {var} to use the configured host"));
    }
    err.into_err()
}

static HOST_FLAG: OnceLock<String> = OnceLock::new();

pub(crate) const HOST_FLAG_NAME: &str = "--host";

pub fn set_host_flag(raw: &str) -> Result<()> {
    let host = validate_host_flag(raw)?;
    let _ = HOST_FLAG.set(host);
    Ok(())
}

pub fn host_flag() -> Option<&'static str> {
    HOST_FLAG.get().map(String::as_str)
}

pub(crate) fn validate_host_flag(raw: &str) -> Result<String> {
    validate_dest_flag(HOST_FLAG_NAME, raw)
}

pub(crate) fn validate_dest_flag(flag: &str, raw: &str) -> Result<String> {
    ssh_dest_rule(raw).map_err(|why| {
        let mut err = fail!(
            "{flag} {} is not an SSH destination: {why}",
            shown_value(&without_password(raw))
        )
        .now(format!(
            "pass one SSH destination: an alias, hostname, or user@hostname, e.g. {flag} me@dev-box"
        ));
        if why == DestRefusal::Uri {
            for step in uri_steps(raw) {
                err = err.now(step);
            }
        }
        err.into_err()
    })
}

fn shown_value(raw: &str) -> String {
    if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        format!("{raw:?}")
    } else {
        format!("`{raw}`")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Source {
    Default,
    File(PathBuf),
    Env(&'static str),
    Flag(&'static str),
    Profile { name: String, file: PathBuf },
}

#[derive(Debug, Default)]
pub(crate) struct Won(BTreeMap<&'static str, Source>);

impl Won {
    fn set(&mut self, key: &'static str, from: &Path) {
        self.0.insert(key, Source::File(from.to_path_buf()));
    }

    fn set_env(&mut self, key: &'static str, var: &'static str) {
        self.0.insert(key, Source::Env(var));
    }

    fn set_flag(&mut self, key: &'static str, flag: &'static str) {
        self.0.insert(key, Source::Flag(flag));
    }

    fn set_profile(&mut self, key: &'static str, name: &str, file: &Path) {
        self.0.insert(
            key,
            Source::Profile {
                name: name.to_string(),
                file: file.to_path_buf(),
            },
        );
    }

    pub(crate) fn of(&self, key: &str) -> Source {
        self.0.get(key).cloned().unwrap_or(Source::Default)
    }
}

#[derive(Debug)]
pub(crate) enum LayerState {
    Loaded,
    Absent,
    Broken(String),
}

#[derive(Debug)]
pub(crate) struct Layer {
    pub label: &'static str,
    pub path: PathBuf,
    pub pointed: bool,
    pub state: LayerState,
}

#[derive(Debug)]
pub(crate) struct Resolved {
    pub config: Config,
    pub layers: Vec<Layer>,
    pub won: Won,
    pub ignored: Vec<PathBuf>,
    pub profile: Option<Selected>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Selected {
    pub name: String,
    pub from: Source,
    pub found: bool,
}

#[cfg(test)]
pub(crate) fn resolve_layers_in(
    config_home: &Path,
    global: Option<&Path>,
    env: &BTreeMap<String, String>,
) -> Result<Resolved> {
    resolve_layers_with(config_home, global, env, Typed::default())
}

pub(crate) fn resolve_layers_with(
    config_home: &Path,
    global: Option<&Path>,
    env: &BTreeMap<String, String>,
    typed: Typed<'_>,
) -> Result<Resolved> {
    let mut config = Config::default();
    let mut won = Won::default();
    let mut layers: Vec<Layer> = Vec::new();

    // ULAK_CONFIG relocates the global layer; as its own layer it would become a project marker.
    let pointed = env_value(env, "ULAK_CONFIG");
    let global_path = global_layer_path_in(global.map(Path::to_path_buf), env);

    let planned = [
        (global_path, "global", true),
        (Some(config_home.join(PROJECT_CONFIG)), "project", false),
        (Some(config_home.join(LOCAL_CONFIG)), "local", false),
    ];
    for (path, label, is_global) in planned {
        let Some(path) = path else { continue };
        let is_pointed = is_global && pointed.is_some();
        // A file named by ULAK_CONFIG was asked for, so its absence is refused.
        if is_pointed && !path.exists() {
            layers.push(Layer {
                label,
                path: path.clone(),
                pointed: true,
                state: LayerState::Broken(ui::flatten(
                    &fail!("ULAK_CONFIG names {}, which does not exist", path.display())
                        .now("point ULAK_CONFIG at a readable Ulak TOML file, or unset it")
                        .into_err(),
                )),
            });
            continue;
        }
        let state = match read_layer(&path) {
            Ok(Some(layer)) => {
                config.apply(layer, is_global, &path, &mut won);
                LayerState::Loaded
            }
            Ok(None) => LayerState::Absent,
            Err(e) => LayerState::Broken(ui::flatten(&e)),
        };
        layers.push(Layer {
            label,
            path,
            pointed: is_pointed,
            state,
        });
    }
    let selected = select_profile(&mut config, env, typed.profile, &mut won);
    apply_env(&mut config, env, &mut won)?;
    if let Some(host) = typed.host {
        config.host = Some(host.to_string());
        won.set_flag("host", HOST_FLAG_NAME);
    }
    Ok(Resolved {
        config,
        layers,
        won,
        ignored: misplaced_layers(config_home),
        profile: selected,
    })
}

fn select_profile(
    config: &mut Config,
    env: &BTreeMap<String, String>,
    flag: Option<&str>,
    won: &mut Won,
) -> Option<Selected> {
    let (name, from) = match (flag, env_value(env, PROFILE_ENV)) {
        (Some(name), _) => (name, Source::Flag(PROFILE_FLAG_NAME)),
        (None, Some(name)) => (name, Source::Env(PROFILE_ENV)),
        (None, None) => return None,
    };
    let Some(profile) = config.profiles.get(name).cloned() else {
        return Some(Selected {
            name: name.to_string(),
            from,
            found: false,
        });
    };
    if let Some(Sourced { value, from }) = profile.host.clone() {
        config.host = Some(value);
        won.set_profile("host", name, &from);
    }
    if let Some(Sourced { value, from }) = profile.max_delete {
        config.sync.max_delete = value;
        won.set_profile("sync.max_delete", name, &from);
    }
    if let Some(Sourced { value, from }) = profile.no_history {
        config.sync.no_history = value;
        won.set_profile("sync.no_history", name, &from);
    }
    if let Some(Sourced { value, from }) = profile.forward_auto {
        config.forward.auto = value;
        won.set_profile("forward.auto", name, &from);
    }
    config.profile = Some(ActiveProfile {
        name: name.to_string(),
        from: from.clone(),
    });
    Some(Selected {
        name: name.to_string(),
        from,
        found: true,
    })
}

#[cfg(test)]
fn load_layers_in(
    config_home: &Path,
    global: Option<&Path>,
    env: &BTreeMap<String, String>,
) -> Result<Config> {
    load_layers_with(config_home, global, env, Typed::default())
}

pub(crate) struct EnvVar {
    pub name: &'static str,
    pub key: Option<&'static str>,
    /// Never shown: `ulak config` reports only that it is set.
    pub secret: bool,
}

pub(crate) const ENV_TEST_PREFIX: &str = "ULAK_TEST_";

pub(crate) const ENV_VARS: &[EnvVar] = &[
    EnvVar {
        name: "ULAK_CONFIG",
        key: None,
        secret: false,
    },
    EnvVar {
        name: "ULAK_GLOBAL_CONFIG_AUTO",
        key: None,
        secret: false,
    },
    EnvVar {
        name: "ULAK_WORKSPACE_UUID",
        key: None,
        secret: false,
    },
    EnvVar {
        name: "ULAK_SSH_KEY",
        key: None,
        secret: true,
    },
    EnvVar {
        name: "ULAK_SSH_KEY_FILE",
        key: None,
        secret: false,
    },
    EnvVar {
        name: "ULAK_KNOWN_HOSTS",
        key: None,
        secret: false,
    },
    EnvVar {
        name: PROFILE_ENV,
        key: None,
        secret: false,
    },
    EnvVar {
        name: "ULAK_HOST",
        key: Some("host"),
        secret: false,
    },
    EnvVar {
        name: "ULAK_WORKSPACE_NAMESPACE",
        key: Some("workspace.namespace"),
        secret: false,
    },
    EnvVar {
        name: "ULAK_SYNC_EXCLUDE",
        key: Some("sync.exclude"),
        secret: false,
    },
    EnvVar {
        name: "ULAK_SYNC_INCLUDE",
        key: Some("sync.include"),
        secret: false,
    },
    EnvVar {
        name: "ULAK_SYNC_PROTECT",
        key: Some("sync.protect"),
        secret: false,
    },
    EnvVar {
        name: "ULAK_SYNC_MAX_DELETE",
        key: Some("sync.max_delete"),
        secret: false,
    },
    EnvVar {
        name: "ULAK_SYNC_NO_HISTORY",
        key: Some("sync.no_history"),
        secret: false,
    },
    EnvVar {
        name: "ULAK_FORWARD_AUTO",
        key: Some("forward.auto"),
        secret: false,
    },
    EnvVar {
        name: "ULAK_FORWARD_REMAP",
        key: Some("forward.remap"),
        secret: false,
    },
    EnvVar {
        name: "ULAK_FORWARD_EXTRA",
        key: Some("forward.extra"),
        secret: false,
    },
    EnvVar {
        name: "ULAK_FORWARD_REVERSE",
        key: Some("forward.reverse"),
        secret: false,
    },
    EnvVar {
        name: "ULAK_SERVICE_AUTO",
        key: Some("service.auto"),
        secret: false,
    },
];

pub fn declared_workspace_uuid() -> Result<Option<String>> {
    declared_workspace_uuid_in(&std::env::vars().collect())
}

fn declared_workspace_uuid_in(env: &BTreeMap<String, String>) -> Result<Option<String>> {
    let Some(raw) = env_value(env, "ULAK_WORKSPACE_UUID") else {
        return Ok(None);
    };
    // Compared byte for byte with the manifest, so a stray newline would change the identity.
    if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(
            fail!("ULAK_WORKSPACE_UUID is not a workspace identity: `{raw}`")
                .now("use one word with no spaces, such as the uuid ulak minted for this workspace")
                .into_err(),
        );
    }
    Ok(Some(raw.to_string()))
}

pub(crate) fn env_var_for(key: &str) -> Option<&'static str> {
    ENV_VARS.iter().find(|v| v.key == Some(key)).map(|v| v.name)
}

pub(crate) fn global_layer_path() -> Option<PathBuf> {
    global_layer_path_in(global_config_path(), &std::env::vars().collect())
}

fn global_layer_path_in(
    default: Option<PathBuf>,
    env: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    match env_value(env, "ULAK_CONFIG") {
        Some(raw) => Some(PathBuf::from(raw)),
        None => default,
    }
}

// An empty variable is unset: `ULAK_HOST=${MAYBE}` leaves the layer below in charge.
fn env_value<'a>(env: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    env.get(name).map(String::as_str).filter(|v| !v.is_empty())
}

fn apply_env(config: &mut Config, env: &BTreeMap<String, String>, won: &mut Won) -> Result<()> {
    for var in ENV_VARS {
        let Some(raw) = env_value(env, var.name) else {
            continue;
        };
        if let Some(key) = var.key {
            won.set_env(key, var.name);
        }
        match var.name {
            // Read before the layers: it decides which file the global layer is.
            "ULAK_CONFIG" => {}
            // Env-only: it decides whether the global config gets written; refused here so a typo
            // cannot silently mean yes.
            "ULAK_GLOBAL_CONFIG_AUTO" => {
                env_bool(var.name, raw)?;
            }
            // Read in `select_profile`: a profile is a layer under the variables.
            PROFILE_ENV => {}
            "ULAK_HOST" => config.host = Some(raw.to_string()),
            "ULAK_WORKSPACE_NAMESPACE" => config.workspace.namespace = Some(raw.to_string()),
            "ULAK_SYNC_EXCLUDE" => config.sync.exclude = env_list(raw),
            "ULAK_SYNC_INCLUDE" => config.sync.include = env_list(raw),
            "ULAK_SYNC_PROTECT" => config.sync.protect = env_list(raw),
            "ULAK_SYNC_MAX_DELETE" => config.sync.max_delete = env_budget(var.name, raw)?,
            "ULAK_SYNC_NO_HISTORY" => {
                config.sync.no_history = raw.parse().map_err(|()| {
                    fail!(
                        "{} is not a choice for a file with no shared history: `{raw}`",
                        var.name
                    )
                    .now(format!(
                        "set {}=send to send this machine's copy, or {}=hold to keep both",
                        var.name, var.name
                    ))
                    .into_err()
                })?
            }
            "ULAK_FORWARD_AUTO" => config.forward.auto = env_bool(var.name, raw)?,
            "ULAK_FORWARD_REMAP" => config.forward.remap = env_remap(var.name, raw)?,
            "ULAK_FORWARD_EXTRA" => {
                config.forward.extra = extra_from(env_list(raw))
                    .map_err(|why| env_ports_refusal(var.name, why, "8080\\n18080:8080"))?
            }
            "ULAK_FORWARD_REVERSE" => {
                config.forward.reverse = reverse_from(env_list(raw))
                    .map_err(|why| env_ports_refusal(var.name, why, "9003\\n19003:9003"))?
            }
            "ULAK_SERVICE_AUTO" => config.service.auto = env_bool(var.name, raw)?,
            _ => {}
        }
    }
    Ok(())
}

// Newline-separated: a gitignore pattern may hold commas, spaces or colons; no `\n` escape.
fn env_list(raw: &str) -> Vec<String> {
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

fn env_bool(name: &str, raw: &str) -> Result<bool> {
    match raw {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(fail!("{name} is not a boolean: `{other}`")
            .now(format!("set {name} to true or false"))
            .into_err()),
    }
}

fn env_remap(name: &str, raw: &str) -> Result<BTreeMap<u16, u16>> {
    let refuse = |why: String| {
        fail!("{name} is not a port remap: {why}")
            .now(format!(
                "set {name} to SERVER:LOCAL pairs, one per line, for example {name}=5432:15432"
            ))
            .into_err()
    };
    let mut pairs = Vec::new();
    for entry in env_list(raw) {
        let Some((remote, local)) = entry.split_once(':') else {
            return Err(refuse(format!("`{entry}` has no `:`")));
        };
        pairs.push((remote.trim().to_string(), local.trim().to_string()));
    }
    remap_from(pairs.iter().map(|(r, l)| (r.as_str(), l.clone()))).map_err(refuse)
}

fn env_ports_refusal(name: &str, why: String, example: &str) -> anyhow::Error {
    fail!("{name} is not a port list: {why}")
        .now(format!(
            "set {name} to one entry per line, for example {name}=$'{example}'"
        ))
        .into_err()
}

pub fn parse_delete_budget(raw: &str) -> Result<DeleteBudget> {
    raw.parse().map_err(|()| {
        fail!("--max-delete is not a deletion budget: `{raw}`")
            .now("pass a number, for example --max-delete=25")
            .now(format!(
                "or lift the limit entirely: --max-delete={UNLIMITED}"
            ))
            .into_err()
    })
}

fn env_budget(name: &str, raw: &str) -> Result<DeleteBudget> {
    raw.parse().map_err(|()| {
        fail!("{name} is not a deletion budget: `{raw}`")
            .now(format!("set {name} to a number, for example {name}=25"))
            .now(format!("or lift the limit entirely: {name}={UNLIMITED}"))
            .into_err()
    })
}

fn ssh_dest(config: &Config) -> Result<String> {
    let Some(raw_host) = config.host.as_deref() else {
        let mut err = fail!("no server is configured for this workspace")
            .now("set host = \"<ssh-host>\" in ulak.toml, ulak.local.toml, or your global config");
        if let Some(var) = env_var_for("host") {
            err = err.now(format!("or set it for this run: {var}=<ssh-host>"));
        }
        return Err(err
            .now("or create a project config: ulak init <ssh-host>")
            .into_err());
    };
    validate_ssh_dest(raw_host)
}

pub(crate) fn validate_ssh_dest(raw_host: &str) -> Result<String> {
    ssh_dest_rule(raw_host).map_err(|why| match why {
        DestRefusal::Empty => fail!("the configured SSH host is empty")
            .now("set it to an SSH alias, hostname, or user@hostname")
            .now("or remove that host line to inherit an earlier config layer")
            .into_err(),
        DestRefusal::Invalid => fail!("the configured SSH host is not a valid destination")
            .now("use one SSH destination: an alias, hostname, or user@hostname")
            .into_err(),
        DestRefusal::Uri => {
            let mut err = fail!(
                "the configured SSH host is a URI, not an SSH destination: `{}`",
                without_password(raw_host.trim())
            )
            .now("use one SSH destination: an alias, hostname, or user@hostname");
            for step in uri_steps(raw_host) {
                err = err.now(step);
            }
            err.into_err()
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DestRefusal {
    Empty,
    Invalid,
    /// `scheme://…`, the spelling `DOCKER_HOST=ssh://user@host` teaches.
    Uri,
}

impl std::fmt::Display for DestRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            DestRefusal::Empty => "it is empty",
            DestRefusal::Invalid => {
                "it would reach ssh or rsync as an option, or is not one destination"
            }
            DestRefusal::Uri => "it is a URI, which ssh reads as a server and rsync as a path",
        })
    }
}

/// The one rule a host must pass, wherever it was written: `validate_ssh_dest`
/// for config layers and `init`, `validate_dest_flag` for `--host` and
/// `ulak volume copy`'s `--from`/`--to`.
///
/// A `scheme://` host is refused because the two tools it reaches read it
/// differently. OpenSSH 10.3p1 takes `ssh://[user@]host[:port]` as a
/// destination: `ssh ssh://dev@127.0.0.1:2222 true` answers `connect to host
/// 127.0.0.1 port 2222`, so `doctor` reported such a host ready. rsync 3.5.1
/// splits the same word at its first colon: `rsync -e <logger> src/
/// 'ssh://dev@127.0.0.1:2222:.ulak/x/'` asks the transport for host `ssh`
/// and path `//dev@127.0.0.1:2222:.ulak/x/`. That ssh rides the control
/// socket already open to the real server, so the receiver starts there
/// with an absolute path: `rsync: [Receiver] mkdir "//<host>:.ulak/…" failed`
/// (`[Receiver=3.5.2]`, the server's rsync), from the first Compose command.
///
/// Refused, not translated to `user@host`: the destination's exact bytes
/// name the control socket (`Ssh::control_path`), partition sync receipts
/// (`WorkspaceKey::state_key`) and are compared with a declared stack's pin
/// (`drift_of`), so two spellings of one server would be two destinations.
/// And a port has no place in `user@host` at all.
fn ssh_dest_rule(raw_host: &str) -> std::result::Result<String, DestRefusal> {
    let host = raw_host.trim();
    if host.is_empty() {
        return Err(DestRefusal::Empty);
    }
    let (user, target) = host
        .rsplit_once('@')
        .map_or((None, host), |(user, target)| (Some(user), target));
    if host.starts_with('-')
        || target.starts_with('-')
        || target.is_empty()
        || user.is_some_and(|user| user.is_empty() || user.contains('@'))
        || host.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(DestRefusal::Invalid);
    }
    if host.contains("://") {
        return Err(DestRefusal::Uri);
    }
    Ok(host.to_string())
}

/// The next steps for a host refused as `DestRefusal::Uri`, as far as the
/// URI itself can say them.
///
/// Only an `ssh://` URI names an SSH server, so only that one is respelled;
/// `tcp://` and the rest name a Docker endpoint Ulak does not speak to. The
/// respelling is offered only when it passes the rule it is offered under.
/// A URI as a refusal may repeat it: `ssh://me:secret@box` with the secret
/// gone. The refusal goes to a terminal, a CI log and the service's log,
/// and none of them is a place for a password someone typed by mistake.
fn without_password(raw: &str) -> String {
    let Some((scheme, rest)) = raw.split_once("://") else {
        return raw.to_string();
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let Some((userinfo, target)) = authority.rsplit_once('@') else {
        return raw.to_string();
    };
    match userinfo.split_once(':') {
        Some((user, _)) => format!("{scheme}://{user}:<password>@{target}{path}"),
        None => raw.to_string(),
    }
}

fn uri_steps(raw_host: &str) -> Vec<String> {
    let host = raw_host.trim();
    let Some((scheme, rest)) = host.split_once("://") else {
        return Vec::new();
    };
    if !scheme.eq_ignore_ascii_case("ssh") {
        return vec![format!(
            "Ulak reaches a server over SSH only, never {scheme}://"
        )];
    }
    let authority = rest.split('/').next().unwrap_or_default();
    let (userinfo, target) = authority
        .rsplit_once('@')
        .map_or((None, authority), |(user, target)| (Some(user), target));
    // `user:password`: the password is neither repeated nor respelled — a
    // colon in the user is where rsync would cut the word (see the rule).
    let (user, password) = match userinfo.map(|info| info.split_once(':')) {
        Some(Some((user, _))) => (Some(user), true),
        _ => (userinfo, false),
    };
    let mut steps = Vec::new();
    if password {
        steps.push(
            "a password cannot ride in the host either: Ulak signs in with an SSH key or agent"
                .to_string(),
        );
    }
    let (name, port) = target
        .rsplit_once(':')
        .map_or((target, None), |(name, port)| (name, Some(port)));
    // An IPv6 literal is not respelled: rsync 3.5.1 reads a destination
    // starting `::1:` as daemon syntax and asks the transport for an empty
    // host, so a bare address is no better than the URI was.
    if name.contains(':') || name.contains('[') {
        return steps;
    }
    let port = port.filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    let plain = match user {
        Some(user) => format!("{user}@{name}"),
        None => name.to_string(),
    };
    if ssh_dest_rule(&plain).is_err() || plain.contains(':') {
        return steps;
    }
    let Some(port) = port else {
        steps.push(format!("drop the scheme: {plain}"));
        return steps;
    };
    let user_line = user.map(|u| format!(", User {u}")).unwrap_or_default();
    steps.push(format!(
        "a port cannot ride in the host: in ~/.ssh/config add `Host <alias>` with HostName {name}{user_line}, Port {port}, then use <alias>"
    ));
    steps
}

fn read_layer(path: &Path) -> Result<Option<RawLayer>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let layer: RawLayer = toml::from_str(&text).map_err(|e| {
        fail!("{} is not valid Ulak TOML: {e}", path.display())
            .now(format!("fix the syntax in {}", path.display()))
            .into_err()
    })?;
    Ok(Some(layer))
}

pub fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            fail!("HOME is not set")
                .now("export HOME to your home directory and retry")
                .into_err()
        })
}

pub fn machine_config() -> Config {
    machine_config_in(&std::env::vars().collect())
}

fn machine_config_in(env: &BTreeMap<String, String>) -> Config {
    let mut config = Config::default();
    let mut won = Won::default();
    // ULAK_CONFIG relocates this layer here too, or the service would read another global config.
    let global = match env_value(env, "ULAK_CONFIG") {
        Some(raw) => Some(PathBuf::from(raw)),
        None => global_config_path(),
    };
    if let Some(path) = global
        && let Ok(Some(layer)) = read_layer(&path)
    {
        config.apply(layer, true, &path, &mut won);
    }
    // Nobody typed a command, so a bad value keeps the default; the next command refuses it.
    let _ = apply_env(&mut config, env, &mut won);
    config
}

pub fn global_config_auto() -> bool {
    global_config_auto_in(&std::env::vars().collect())
}

fn global_config_auto_in(env: &BTreeMap<String, String>) -> bool {
    if env_value(env, "ULAK_CONFIG").is_some() {
        return false;
    }
    match env_value(env, "ULAK_GLOBAL_CONFIG_AUTO") {
        Some(raw) => env_bool("ULAK_GLOBAL_CONFIG_AUTO", raw).unwrap_or(true),
        None => true,
    }
}

pub fn global_config_path() -> Option<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(x) => PathBuf::from(x),
        None => home_dir().ok()?.join(".config"),
    };
    Some(base.join("ulak/config.toml"))
}

/// Compose's own derived-name normalization: lowercase, delete outside `[a-z0-9_-]`, trim leading
/// non-alphanumerics. Must match the server exactly, unlike `sanitize_name`.
pub fn docker_project_name(raw: &str) -> String {
    raw.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '-')
        .skip_while(|c| !c.is_ascii_alphanumeric())
        .collect()
}

pub fn sanitize_name(raw: &str) -> String {
    let mut out: String = raw
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    out = out.trim_matches('-').to_string();
    if out.is_empty() {
        out = "project".into();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn load_at(dir: &Path, global: Option<&Path>) -> Result<Project> {
        let inv = Invocation::capture_in(dir, &[], BTreeMap::new())?;
        Project::load_with_global(inv, global)
    }

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    fn hosted_at(dir: &Path, host: Option<&str>) -> Project {
        if let Some(host) = host {
            write(&dir.join(PROJECT_CONFIG), &format!("host = \"{host}\"\n"));
        }
        write(&dir.join("compose.yaml"), "services: {}\n");
        load_at(dir, None).expect("a project with a compose file")
    }

    #[test]
    fn a_pinned_stack_still_wins_but_carries_the_host_the_config_now_names() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let mut project = hosted_at(&dir, Some("new-server"));
        project.pin_existing_stack("dead-server", "api");

        let destination = project.destination().expect("a pinned destination");
        assert_eq!(
            destination.dest, "dead-server",
            "routing follows the declaration"
        );
        assert_eq!(
            destination.drift,
            Some(DestinationDrift::Configured("new-server".into())),
            "and the displaced host survives, or no report can name it"
        );
        assert_eq!(
            project.ssh_dest().unwrap(),
            "dead-server",
            "ssh_dest is the same one answer, not a second cascade"
        );
        assert_eq!(
            project.config.host.as_deref(),
            Some("new-server"),
            "the merged config is left intact — overwriting it was the bug"
        );
        assert_eq!(
            project.compose_model_project_name(),
            Some("api"),
            "the identity half of the pin still reaches model resolution"
        );
    }

    #[test]
    fn a_pin_that_agrees_with_the_config_reports_no_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let mut project = hosted_at(&dir, Some("same-server"));
        project.pin_existing_stack("same-server", "api");

        let destination = project.destination().unwrap();
        assert_eq!(destination.dest, "same-server");
        assert_eq!(destination.drift, None);
    }

    #[test]
    fn a_pin_over_a_config_with_no_host_is_unconfigured_not_a_disagreement() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let mut project = hosted_at(&dir, None);
        assert!(
            project.destination().is_err(),
            "with no pin and no host there is nothing to address"
        );
        project.pin_existing_stack("dead-server", "api");

        let destination = project.destination().expect("the pin answers alone");
        assert_eq!(destination.dest, "dead-server");
        assert_eq!(destination.drift, Some(DestinationDrift::Unconfigured));
    }

    #[test]
    fn a_pin_does_not_hide_an_invalid_configured_host() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let mut project = hosted_at(&dir, Some("-oProxyCommand=x"));
        project.pin_existing_stack("dead-server", "api");

        let err = project
            .destination()
            .expect_err("an invalid host is an error, not a drift");
        assert!(
            ui::flatten(&err).contains("not a valid destination"),
            "{}",
            ui::flatten(&err)
        );
        assert!(project.ssh_dest().is_err());
    }

    #[test]
    fn an_unpinned_project_answers_the_configured_host_with_no_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let project = hosted_at(&dir, Some("only-server"));

        let destination = project.destination().unwrap();
        assert_eq!(destination.dest, "only-server");
        assert_eq!(destination.drift, None);
    }

    #[test]
    fn layers_under_dot_config_are_reported_as_ignored_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        write(&home.join(LOCAL_CONFIG), "host = \"read-me\"\n");
        let clean = resolve_layers_in(home, None, &env(&[])).unwrap();
        assert!(clean.ignored.is_empty(), "{:?}", clean.ignored);

        write(
            &home.join(".config").join(LOCAL_CONFIG),
            "host = \"stale\"\n",
        );
        write(&home.join(".config").join(PROJECT_CONFIG), "");
        let resolved = resolve_layers_in(home, None, &env(&[])).unwrap();
        assert_eq!(
            resolved.config.host.as_deref(),
            Some("read-me"),
            "the .config copy must not win, or moving it would change behaviour"
        );
        assert_eq!(
            resolved.ignored,
            vec![
                home.join(".config").join(PROJECT_CONFIG),
                home.join(".config").join(LOCAL_CONFIG),
            ]
        );
    }

    #[test]
    fn every_setting_has_an_environment_variable() {
        let src = include_str!("config.rs");
        let mut want: Vec<String> = Vec::new();
        let mut section: Option<&str> = None;
        for line in src.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("struct Raw") {
                let name = rest.trim_end_matches(" {");
                section = match name {
                    "Layer" => Some(""),
                    "Workspace" => Some("workspace"),
                    "Sync" => Some("sync"),
                    "Forward" => Some("forward"),
                    "Service" => Some("service"),
                    "Profile" | "ProfileSync" | "ProfileForward" => Some("profiles"),
                    _ => panic!("unknown config struct Raw{name}: teach this test its prefix"),
                };
                continue;
            }
            let Some(prefix) = section else { continue };
            if line == "}" {
                section = None;
                continue;
            }
            if prefix == "profiles" {
                continue;
            }
            let Some((field, _)) = line.split_once(": Option<") else {
                continue;
            };
            if ["workspace", "sync", "forward", "service", "profiles"].contains(&field)
                && prefix.is_empty()
            {
                continue;
            }
            want.push(if prefix.is_empty() {
                field.to_string()
            } else {
                format!("{prefix}.{field}")
            });
        }
        assert!(
            want.contains(&"sync.max_delete".to_string()) && want.len() >= 8,
            "the schema scrape found {want:?} — the parser above stopped matching the source"
        );
        for key in want {
            // `service.notify` is parsed but never read, so it has no variable.
            if key == "service.notify" {
                assert!(
                    env_var_for(&key).is_none(),
                    "{key} is dead; it must not gain a variable"
                );
                continue;
            }
            assert!(
                env_var_for(&key).is_some(),
                "{key} has no ULAK_* variable: add a row to ENV_VARS"
            );
        }
    }

    #[test]
    fn every_row_in_the_table_reaches_a_field() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        for var in ENV_VARS {
            let Some(key) = var.key else { continue };
            let probe = match key {
                "sync.max_delete" => "7",
                "sync.no_history" => "hold",
                "forward.auto" | "service.auto" => "false",
                "forward.remap" => "5432:15432",
                "forward.extra" => "18080:8080",
                "forward.reverse" => "9003",
                _ => "probe",
            };
            let got = load_layers_in(home, None, &env(&[(var.name, probe)])).unwrap();
            let changed = match key {
                "host" => got.host.as_deref() == Some("probe"),
                "workspace.namespace" => got.workspace.namespace.as_deref() == Some("probe"),
                "sync.exclude" => got.sync.exclude == ["probe"],
                "sync.include" => got.sync.include == ["probe"],
                "sync.protect" => got.sync.protect == ["probe"],
                "sync.max_delete" => got.sync.max_delete == DeleteBudget::Limit(7),
                "sync.no_history" => got.sync.no_history == NoHistory::Hold,
                "forward.auto" => !got.forward.auto,
                "forward.remap" => got.forward.remap == BTreeMap::from([(5432, 15432)]),
                "forward.extra" => {
                    got.forward.extra
                        == [ExtraPort {
                            local: Some(18080),
                            remote: 8080,
                        }]
                }
                "forward.reverse" => {
                    got.forward.reverse
                        == [ReversePort {
                            remote: 9003,
                            local: 9003,
                        }]
                }
                "service.auto" => !got.service.auto,
                other => panic!("{other} has a row but this test cannot see it take effect"),
            };
            assert!(changed, "{} set {key} to nothing", var.name);
        }
    }

    #[test]
    fn the_environment_wins_over_every_file() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let global = tmp.path().join("global.toml");
        write(&global, "host = \"global\"\n");
        write(&home.join(PROJECT_CONFIG), "host = \"project\"\n");
        write(&home.join(LOCAL_CONFIG), "host = \"local\"\n");

        let files = load_layers_in(home, Some(&global), &BTreeMap::new()).unwrap();
        assert_eq!(files.host.as_deref(), Some("local"));

        let with_env = load_layers_in(home, Some(&global), &env(&[("ULAK_HOST", "env")])).unwrap();
        assert_eq!(with_env.host.as_deref(), Some("env"));
    }

    #[test]
    fn the_host_flag_outranks_the_environment_and_every_file() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let global = tmp.path().join("global.toml");
        write(&global, "host = \"global\"\n");
        let resolve = |vars: &[(&str, &str)], flag: Option<&str>| {
            resolve_layers_with(
                home,
                Some(&global),
                &env(vars),
                Typed {
                    host: flag,
                    profile: None,
                },
            )
            .unwrap()
        };

        let only_global = resolve(&[], Some("typed"));
        assert_eq!(only_global.config.host.as_deref(), Some("typed"));
        write(&home.join(PROJECT_CONFIG), "host = \"project\"\n");
        write(&home.join(LOCAL_CONFIG), "host = \"local\"\n");
        let everything = resolve(&[("ULAK_HOST", "env")], Some("typed"));
        assert_eq!(everything.config.host.as_deref(), Some("typed"));
        assert_eq!(everything.won.of("host"), Source::Flag("--host"));

        let without = resolve(&[("ULAK_HOST", "env")], None);
        assert_eq!(without.config.host.as_deref(), Some("env"));
        assert_eq!(without.won.of("host"), Source::Env("ULAK_HOST"));
    }

    #[test]
    fn a_selected_profile_layers_over_the_files_and_under_the_environment() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let global = tmp.path().join("global.toml");
        write(
            &global,
            "host = \"global\"\n[profiles.gpu]\nhost = \"me@gpu-global\"\n[profiles.gpu.sync]\nno_history = \"hold\"\n[profiles.cpu]\nhost = \"me@cpu-box\"\n",
        );
        write(
            &home.join(PROJECT_CONFIG),
            "host = \"project\"\n[profiles.gpu.forward]\nauto = false\n[profiles.edge]\nhost = \"edge\"\n",
        );
        write(
            &home.join(LOCAL_CONFIG),
            "[profiles.gpu]\nhost = \"me@gpu-local\"\n[profiles.gpu.sync]\nmax_delete = 3\n",
        );
        let resolve = |vars: &[(&str, &str)], typed: Typed<'_>| {
            resolve_layers_with(home, Some(&global), &env(vars), typed).unwrap()
        };
        let flag = |name| Typed {
            host: None,
            profile: Some(name),
        };

        let none = resolve(&[], Typed::default());
        assert_eq!(
            none.config.profiles.keys().collect::<Vec<_>>(),
            ["cpu", "edge", "gpu"]
        );
        assert_eq!(none.config.host.as_deref(), Some("project"));
        assert_eq!(none.config.profile, None);
        assert_eq!(none.profile, None);
        assert!(none.config.forward.auto);

        let gpu = resolve(&[], flag("gpu"));
        let local = home.join(LOCAL_CONFIG);
        assert_eq!(gpu.config.host.as_deref(), Some("me@gpu-local"));
        assert_eq!(
            gpu.won.of("host"),
            Source::Profile {
                name: "gpu".into(),
                file: local.clone()
            }
        );
        assert_eq!(gpu.config.sync.no_history, NoHistory::Hold);
        assert_eq!(
            gpu.won.of("sync.no_history"),
            Source::Profile {
                name: "gpu".into(),
                file: global.clone()
            }
        );
        assert_eq!(gpu.config.sync.max_delete, DeleteBudget::Limit(3));
        assert!(!gpu.config.forward.auto);
        assert_eq!(
            gpu.won.of("forward.auto"),
            Source::Profile {
                name: "gpu".into(),
                file: home.join(PROJECT_CONFIG)
            }
        );
        assert_eq!(
            gpu.config.profile,
            Some(ActiveProfile {
                name: "gpu".into(),
                from: Source::Flag(PROFILE_FLAG_NAME),
            })
        );
        assert_eq!(gpu.won.of("sync.include"), Source::Default);

        let typed = resolve(&[(PROFILE_ENV, "cpu")], flag("edge"));
        assert_eq!(typed.config.host.as_deref(), Some("edge"));
        let exported = resolve(&[(PROFILE_ENV, "cpu")], Typed::default());
        assert_eq!(exported.config.host.as_deref(), Some("me@cpu-box"));
        assert_eq!(
            exported.config.profile.unwrap().from,
            Source::Env(PROFILE_ENV)
        );
        let blank = resolve(&[(PROFILE_ENV, "")], Typed::default());
        assert_eq!(blank.profile, None, "an empty variable is an unset one");

        let over = resolve(
            &[("ULAK_HOST", "env-box"), ("ULAK_SYNC_NO_HISTORY", "send")],
            flag("gpu"),
        );
        assert_eq!(over.config.host.as_deref(), Some("env-box"));
        assert_eq!(over.config.sync.no_history, NoHistory::Send);
        assert_eq!(over.config.sync.max_delete, DeleteBudget::Limit(3));
        let typed_host = resolve(
            &[],
            Typed {
                host: Some("typed"),
                profile: Some("gpu"),
            },
        );
        assert_eq!(typed_host.config.host.as_deref(), Some("typed"));
        assert_eq!(typed_host.won.of("host"), Source::Flag(HOST_FLAG_NAME));
        assert!(
            !typed_host.config.forward.auto,
            "merged, the rest of the profile holds; whether a profile moved \
             to another server may stand is `load_layers_with`'s question"
        );
    }

    #[test]
    fn a_profile_moved_to_another_server_lends_it_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        write(
            &home.join(PROJECT_CONFIG),
            "host = \"dev\"\n[profiles.scratch]\nhost = \"scratch\"\n[profiles.scratch.sync]\nmax_delete = \"unlimited\"\n[profiles.scratch.forward]\nauto = false\n[profiles.quiet.forward]\nauto = false\n",
        );
        let load = |vars: &[(&str, &str)], host: Option<&str>, profile: Option<&str>| {
            load_layers_with(home, None, &env(vars), Typed { host, profile })
        };

        for (vars, host) in [
            (&[][..], None),
            (&[][..], Some("scratch")),
            (&[("ULAK_HOST", " scratch ")][..], None),
        ] {
            let got = load(vars, host, Some("scratch")).unwrap();
            assert_eq!(got.sync.max_delete, DeleteBudget::Unlimited, "{vars:?}");
            assert!(!got.forward.auto, "{vars:?}");
        }

        for (vars, host, mover) in [
            (&[][..], Some("prod"), "--host prod"),
            (&[("ULAK_HOST", "prod")][..], None, "ULAK_HOST=prod"),
        ] {
            let err = ui::flatten(&load(vars, host, Some("scratch")).unwrap_err());
            assert!(
                err.starts_with(&format!(
                    "--server-profile scratch names scratch, and {mover} sends this command to prod — now: "
                )),
                "{err}"
            );
            assert!(err.contains(&format!("drop {mover}")), "{err}");
            assert!(err.contains("drop --server-profile scratch"), "{err}");
        }

        for (vars, host) in [
            (&[(PROFILE_ENV, "scratch")][..], Some("prod")),
            (&[(PROFILE_ENV, "scratch"), ("ULAK_HOST", "prod")][..], None),
        ] {
            let got = load(vars, host, None).unwrap();
            assert_eq!(got.host.as_deref(), Some("prod"), "{vars:?}");
            assert_eq!(got.sync.max_delete, DeleteBudget::Limit(25), "{vars:?}");
            assert!(got.forward.auto, "{vars:?}");
            assert_eq!(got.profile, None, "{vars:?}");
        }

        let got = load(&[("ULAK_HOST", "prod")], None, Some("quiet")).unwrap();
        assert!(!got.forward.auto);
        let got = load(&[(PROFILE_ENV, "quiet")], Some("prod"), None).unwrap();
        assert!(!got.forward.auto);
        assert_eq!(got.host.as_deref(), Some("prod"));
    }

    #[test]
    fn an_unknown_profile_is_refused_with_the_names_that_exist() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        write(
            &home.join(PROJECT_CONFIG),
            "host = \"project\"\n[profiles.gpu]\nhost = \"gpu\"\n[profiles.cpu]\nhost = \"cpu\"\n",
        );
        let resolved = resolve_layers_with(
            home,
            None,
            &BTreeMap::new(),
            Typed {
                host: None,
                profile: Some("tpu"),
            },
        )
        .unwrap();
        let selected = resolved.profile.clone().unwrap();
        assert!(!selected.found);
        assert_eq!(
            resolved.config.host.as_deref(),
            Some("project"),
            "nothing applied"
        );
        let err = ui::flatten(&refuse_missing_profile(&resolved).unwrap_err());
        assert!(
            err.starts_with("--server-profile `tpu` names no server profile — now: "),
            "{err}"
        );
        assert!(err.contains("pick one that is defined: cpu, gpu"), "{err}");
        assert!(
            err.contains("[profiles.tpu] host = \"<ssh-host>\""),
            "{err}"
        );

        let err = load_layers_in(home, None, &env(&[(PROFILE_ENV, "tpu")]))
            .unwrap_err()
            .to_string();
        let err = ui::flatten(&anyhow::anyhow!(err));
        assert!(
            err.starts_with("ULAK_PROFILE=tpu names no server profile"),
            "{err}"
        );

        let empty = tempfile::tempdir().unwrap();
        let err = load_layers_in(empty.path(), None, &env(&[(PROFILE_ENV, "gpu")])).unwrap_err();
        let err = ui::flatten(&err);
        assert!(err.contains("no profiles are defined"), "{err}");
        assert!(err.contains("or unset ULAK_PROFILE"), "{err}");
    }

    #[test]
    fn a_declared_stack_takes_a_profile_only_for_its_own_server() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        write(
            &home.join(PROJECT_CONFIG),
            "host = \"prod\"\n[profiles.scratch]\nhost = \"scratch-box\"\n[profiles.scratch.sync]\nmax_delete = \"unlimited\"\n[profiles.prod]\nhost = \"prod\"\n[profiles.prod.sync]\nmax_delete = 2\n[profiles.quiet.forward]\nauto = false\n",
        );
        let load = |vars: &[(&str, &str)], profile: Option<&str>| {
            load_layers_for_stack_in(
                home,
                None,
                &env(vars),
                Typed {
                    host: None,
                    profile,
                },
                "prod",
            )
        };

        for (vars, typed) in [
            (&[][..], Some("scratch")),
            (&[(PROFILE_ENV, "scratch")][..], None),
        ] {
            let got = load(vars, typed).unwrap();
            assert_eq!(
                got.sync.max_delete,
                DeleteBudget::Limit(25),
                "{vars:?} {typed:?}"
            );
            assert_eq!(got.profile, None, "set aside for a stack on prod");
            assert_eq!(got.host.as_deref(), Some("prod"));
        }
        let same = load(&[], Some("prod")).unwrap();
        assert_eq!(same.sync.max_delete, DeleteBudget::Limit(2));
        let hostless = load(&[(PROFILE_ENV, "quiet")], None).unwrap();
        assert!(!hostless.forward.auto, "a profile naming no server applies");

        let elsewhere = load(&[(PROFILE_ENV, "defined-in-another-checkout")], None).unwrap();
        assert_eq!(elsewhere.profile, None);
        let typo = ui::flatten(&load(&[], Some("prdo")).unwrap_err());
        assert!(
            typo.contains("pick one that is defined: prod, quiet, scratch"),
            "{typo}"
        );
    }

    #[test]
    fn a_profile_accepts_only_server_settings_under_a_plain_name() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        write(
            &home.join(PROJECT_CONFIG),
            "[profiles.gpu-1_a]\nhost = \"h\"\n[profiles.gpu-1_a.sync]\nmax_delete = \"unlimited\"\nno_history = \"send\"\n[profiles.gpu-1_a.forward]\nauto = true\n",
        );
        load_layers_in(home, None, &BTreeMap::new()).expect("every accepted key");
        for bad in [
            "[profiles.gpu]\nhots = \"typo\"\n",
            "[profiles.gpu.workspace]\nnamespace = \"x\"\n",
            "[profiles.gpu.service]\nauto = false\n",
            "[profiles.gpu.sync]\nexclude = [\"x\"]\n",
            "[profiles.gpu.forward]\nremap = { 5432 = 15432 }\n",
            "[profiles.gpu.sync]\nno_history = \"maybe\"\n",
            "[profiles.\"two words\"]\nhost = \"h\"\n",
            "[profiles.\"-dash\"]\nhost = \"h\"\n",
        ] {
            write(&home.join(PROJECT_CONFIG), bad);
            let err = load_layers_in(home, None, &BTreeMap::new())
                .expect_err(bad)
                .to_string();
            assert!(err.contains("is not valid Ulak TOML"), "{bad}: {err}");
        }
    }

    #[test]
    fn the_host_flag_accepts_a_destination_and_refuses_an_option() {
        for good in ["dev-box", "me@dev-box", "deploy@10.0.0.1", " padded "] {
            assert_eq!(
                validate_host_flag(good).unwrap(),
                good.trim(),
                "{good:?} must be accepted"
            );
        }
        for bad in [
            "-oProxyCommand=anything",
            "user@-oProxyCommand=anything",
            "server -o anything",
            "server\nother",
            "user@",
            "@server",
            "one@two@server",
            "",
            "   ",
        ] {
            let err = ui::flatten(&validate_host_flag(bad).unwrap_err());
            assert!(
                err.starts_with("--host ") && err.contains("is not an SSH destination"),
                "{bad:?}: {err}"
            );
            assert!(!err.contains("configured"), "{bad:?}: {err}");
            assert!(err.contains("now: pass one SSH destination"), "{err}");
        }
        assert!(
            ui::flatten(&validate_host_flag("-oProxyCommand=x").unwrap_err())
                .contains("`-oProxyCommand=x`")
        );
    }

    /// Reported against 0.3.1 with `ULAK_HOST=ssh://dev@127.0.0.1:2222`:
    /// OpenSSH connected, so `doctor` said the server was ready, and the
    /// first Compose command then died inside rsync, which had read the
    /// same word as host `ssh` and a path at the server's root. The layers
    /// a host can be written in all reach the one rule, so each is driven
    /// here rather than the rule alone.
    #[test]
    fn a_uri_is_refused_as_a_host_in_every_layer_that_can_name_one() {
        const URI: &str = "ssh://dev@127.0.0.1:2222";
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let refused = |config: Config, layer: &str| {
            let err = ui::flatten(&ssh_dest(&config).expect_err(layer));
            assert!(
                err.starts_with(&format!(
                    "the configured SSH host is a URI, not an SSH destination: `{URI}`"
                )),
                "{layer}: {err}"
            );
            assert!(
                err.contains("HostName 127.0.0.1, User dev, Port 2222"),
                "{layer}: {err}"
            );
        };

        let global = home.join("global.toml");
        write(&global, &format!("host = \"{URI}\"\n"));
        refused(
            load_layers_in(home, Some(&global), &BTreeMap::new()).unwrap(),
            "global",
        );
        for file in [PROJECT_CONFIG, LOCAL_CONFIG] {
            let dir = home.join(format!("only-{file}"));
            write(&dir.join(file), &format!("host = \"{URI}\"\n"));
            refused(load_layers_in(&dir, None, &BTreeMap::new()).unwrap(), file);
        }
        refused(
            load_layers_in(home, None, &env(&[("ULAK_HOST", URI)])).unwrap(),
            "ULAK_HOST",
        );
        let profiled = home.join("profiled");
        write(
            &profiled.join(PROJECT_CONFIG),
            &format!("host = \"plain-box\"\n[profiles.gpu]\nhost = \"{URI}\"\n"),
        );
        refused(
            load_layers_in(&profiled, None, &env(&[(PROFILE_ENV, "gpu")])).unwrap(),
            "ULAK_PROFILE",
        );
        refused(
            load_layers_with(
                &profiled,
                None,
                &BTreeMap::new(),
                Typed {
                    host: None,
                    profile: Some("gpu"),
                },
            )
            .unwrap(),
            "--server-profile",
        );
        // The same file with no profile selected still reaches its server.
        assert_eq!(
            ssh_dest(&load_layers_in(&profiled, None, &BTreeMap::new()).unwrap()).unwrap(),
            "plain-box"
        );

        // `ulak init <host>` and a recorded declaration's destination.
        assert!(validate_ssh_dest(URI).is_err());
        // `--host`, and `ulak volume copy --from/--to`, in the flag's words.
        for flag in [HOST_FLAG_NAME, "--from", "--to"] {
            let err = ui::flatten(&validate_dest_flag(flag, URI).unwrap_err());
            assert!(
                err.starts_with(&format!(
                    "{flag} `{URI}` is not an SSH destination: it is a URI"
                )),
                "{err}"
            );
            assert!(!err.contains("configured"), "{err}");
            assert!(err.contains("Port 2222"), "{err}");
        }
    }

    /// `ssh://me:secret@box` was refused in words that printed the secret
    /// back and offered `me:secret@box`, which rsync cuts at that colon
    /// exactly as it cut the URI. The refusal names the user and the
    /// server, never the password, in both of its wordings.
    #[test]
    fn a_password_in_a_uri_is_neither_repeated_nor_offered_back() {
        for uri in ["ssh://me:s3cret@box", "ssh://me:s3cret@box:2222/x"] {
            let configured = ui::flatten(&validate_ssh_dest(uri).unwrap_err());
            let flagged = ui::flatten(&validate_dest_flag(HOST_FLAG_NAME, uri).unwrap_err());
            for said in [configured, flagged] {
                assert!(!said.contains("s3cret"), "{said}");
                assert!(said.contains("ssh://me:<password>@box"), "{said}");
                assert!(said.contains("SSH key or agent"), "{said}");
                assert!(!said.contains("me:s") && !said.contains(": me:"), "{said}");
            }
        }
        let plain = ui::flatten(&validate_ssh_dest("ssh://me:s3cret@box").unwrap_err());
        assert!(plain.contains("drop the scheme: me@box"), "{plain}");
        // Nothing to hide leaves the word as typed.
        assert_eq!(without_password("ssh://me@box:22"), "ssh://me@box:22");
        assert_eq!(without_password("me@box"), "me@box");
    }

    /// Reported against 0.3.1: with `ULAK_HOST` set and no `ulak.toml`,
    /// `ulak docker compose ps` reached the server and `ulak docker ps` in
    /// the same directory answered "no Ulak workspace … run: ulak init".
    /// Every layer that needs no checkout answers the host, in the same
    /// order as inside one.
    #[test]
    fn a_command_that_syncs_nothing_finds_its_server_without_a_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("anywhere");
        std::fs::create_dir_all(&cwd).unwrap();
        let global = tmp.path().join("global.toml");
        write(
            &global,
            "host = \"global-box\"\n[profiles.gpu]\nhost = \"gpu-box\"\n",
        );
        let none = BTreeMap::new();
        let typed = |host, profile| Typed { host, profile };
        let dest = |global: Option<&Path>, env: &BTreeMap<String, String>, typed: Typed<'_>| {
            dest_outside_in(&cwd, global, env, typed).unwrap()
        };

        assert_eq!(dest(Some(&global), &none, typed(None, None)), "global-box");
        assert_eq!(
            dest(
                Some(&global),
                &env(&[(PROFILE_ENV, "gpu")]),
                typed(None, None)
            ),
            "gpu-box"
        );
        assert_eq!(
            dest(Some(&global), &none, typed(None, Some("gpu"))),
            "gpu-box"
        );
        assert_eq!(
            dest(
                None,
                &env(&[("ULAK_HOST", "me@env-box")]),
                typed(None, None)
            ),
            "me@env-box"
        );
        assert_eq!(
            dest(
                Some(&global),
                &env(&[("ULAK_HOST", "me@env-box")]),
                typed(Some("typed-box"), None)
            ),
            "typed-box"
        );
    }

    /// Reaching a server without a workspace relaxes nothing else: no host
    /// is still a refusal, now with the step a read-only checkout can
    /// take, and a host that is there obeys the rule every host does.
    #[test]
    fn outside_a_workspace_a_missing_or_unusable_host_is_still_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("anywhere");
        std::fs::create_dir_all(&cwd).unwrap();
        let refusal = |global: Option<&Path>, env: &BTreeMap<String, String>, typed: Typed<'_>| {
            ui::flatten(&dest_outside_in(&cwd, global, env, typed).unwrap_err())
        };

        let said = refusal(None, &BTreeMap::new(), Typed::default());
        assert!(
            said.starts_with(&format!(
                "no Ulak workspace in {} or any parent directory",
                cwd.display()
            )),
            "{said}"
        );
        assert!(said.contains("ulak init <ssh-host>"), "{said}");
        assert!(said.contains("ULAK_HOST=<ssh-host>"), "{said}");
        assert!(said.contains("ulak --host <ssh-host> docker"), "{said}");

        for (host, why) in [
            ("-oProxyCommand=x", "not a valid destination"),
            (
                "ssh://dev@127.0.0.1:2222",
                "is a URI, not an SSH destination",
            ),
        ] {
            let said = refusal(None, &env(&[("ULAK_HOST", host)]), Typed::default());
            assert!(said.contains(why), "{host:?}: {said}");
        }

        // A profile nobody defined, and a global file that does not parse.
        let said = refusal(
            None,
            &BTreeMap::new(),
            Typed {
                host: Some("typed-box"),
                profile: Some("gpu"),
            },
        );
        assert!(said.contains("names no server profile"), "{said}");
        let global = tmp.path().join("global.toml");
        write(&global, "host = \n");
        let said = refusal(
            Some(&global),
            &env(&[("ULAK_HOST", "env-box")]),
            Typed::default(),
        );
        assert!(said.contains("is not valid Ulak TOML"), "{said}");
    }

    /// The refusal is for the scheme, not for anything that merely holds a
    /// colon or a slash: every spelling here reached OpenSSH and rsync as
    /// one destination before the rule existed and still must.
    #[test]
    fn only_a_scheme_makes_a_host_a_uri() {
        for good in [
            "dev-box",
            "me@dev-box",
            "deploy@10.0.0.1",
            "host.example.com",
            "ssh",
            "ssh-box",
            "me@ssh",
        ] {
            assert_eq!(ssh_dest_rule(good).as_deref(), Ok(good), "{good:?}");
        }
        for uri in [
            "ssh://dev-box",
            "ssh://me@dev-box",
            "ssh://me@dev-box:22",
            "SSH://dev-box",
            "tcp://10.0.0.1:2375",
            "unix:///var/run/docker.sock",
            "https://example.com",
            " ssh://dev-box ",
        ] {
            assert_eq!(ssh_dest_rule(uri), Err(DestRefusal::Uri), "{uri:?}");
        }
        // An option stays an option, whatever follows it.
        assert_eq!(
            ssh_dest_rule("-oProxyCommand=ssh://x"),
            Err(DestRefusal::Invalid)
        );
    }

    /// The next step is the destination the URI named, when it named one —
    /// and never a respelling the rule itself would refuse.
    #[test]
    fn a_refused_uri_is_answered_with_the_destination_it_named() {
        let one = |raw: &str| uri_steps(raw).join(" | ");
        assert_eq!(one("ssh://dev-box"), "drop the scheme: dev-box");
        assert_eq!(one("ssh://me@dev-box"), "drop the scheme: me@dev-box");
        assert_eq!(one("SSH://me@dev-box/"), "drop the scheme: me@dev-box");
        assert_eq!(
            one("ssh://dev@127.0.0.1:2222"),
            "a port cannot ride in the host: in ~/.ssh/config add `Host <alias>` with HostName 127.0.0.1, User dev, Port 2222, then use <alias>"
        );
        assert_eq!(
            one("tcp://10.0.0.1:2375"),
            "Ulak reaches a server over SSH only, never tcp://"
        );
        // Nothing to respell: no server, an option, and an IPv6 literal,
        // which rsync would read as its daemon syntax.
        for nothing in [
            "ssh://",
            "ssh://-oProxyCommand=x",
            "ssh://me@",
            "ssh://::1:22",
            "ssh://[::1]",
            "ssh://me@[::1]:2222/path",
        ] {
            assert!(
                uri_steps(nothing).is_empty(),
                "{nothing:?}: {}",
                one(nothing)
            );
        }
    }

    /// CI writes `ULAK_HOST=${MAYBE_UNSET}` constantly. The predictable
    /// answer to the blank that produces is "the layer below still wins",
    /// not "the host is the empty string", which would then be refused as
    /// an invalid destination.
    #[test]
    fn an_empty_variable_is_an_unset_one() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        write(&home.join(PROJECT_CONFIG), "host = \"project\"\n");
        let got = load_layers_in(home, None, &env(&[("ULAK_HOST", "")])).unwrap();
        assert_eq!(got.host.as_deref(), Some("project"));
    }

    #[test]
    fn a_list_variable_is_split_on_newlines_only() {
        let tmp = tempfile::tempdir().unwrap();
        let got = load_layers_in(
            tmp.path(),
            None,
            &env(&[(
                "ULAK_SYNC_EXCLUDE",
                "*.log\n build, with space/ \n\ndata:1\n",
            )]),
        )
        .unwrap();
        assert_eq!(got.sync.exclude, ["*.log", "build, with space/", "data:1"]);
    }

    #[test]
    fn a_list_variable_replaces_the_file_and_does_not_merge() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        write(
            &home.join(PROJECT_CONFIG),
            "[sync]\ninclude = [\".env\", \"keep\"]\n",
        );
        let got = load_layers_in(home, None, &env(&[("ULAK_SYNC_INCLUDE", "only")])).unwrap();
        assert_eq!(got.sync.include, ["only"]);
    }

    #[test]
    fn an_invalid_value_is_refused_quoting_what_was_typed() {
        let tmp = tempfile::tempdir().unwrap();
        let bad = load_layers_in(tmp.path(), None, &env(&[("ULAK_FORWARD_AUTO", "yes")]))
            .unwrap_err()
            .to_string();
        assert!(
            bad.contains("ULAK_FORWARD_AUTO") && bad.contains("`yes`"),
            "{bad}"
        );

        let bad = load_layers_in(tmp.path(), None, &env(&[("ULAK_SYNC_MAX_DELETE", "lots")]))
            .unwrap_err()
            .to_string();
        assert!(
            bad.contains("ULAK_SYNC_MAX_DELETE") && bad.contains("`lots`"),
            "{bad}"
        );
    }

    #[test]
    fn the_service_switch_is_read_from_the_environment_without_a_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let got =
            load_layers_in(tmp.path(), None, &env(&[("ULAK_SERVICE_AUTO", "false")])).unwrap();
        assert!(!got.service.auto);
    }

    #[test]
    fn a_switch_a_file_turned_off_is_turned_back_on_by_its_variable() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let global = home.join("global.toml");
        write(
            &global,
            "[forward]\nauto = false\n[service]\nauto = false\n",
        );

        let files = load_layers_in(home, Some(&global), &BTreeMap::new()).unwrap();
        assert!(
            !files.forward.auto && !files.service.auto,
            "the file must turn both off, or the variable has nothing to overturn"
        );

        let got = load_layers_in(
            home,
            Some(&global),
            &env(&[("ULAK_FORWARD_AUTO", "true"), ("ULAK_SERVICE_AUTO", "true")]),
        )
        .unwrap();
        assert!(got.forward.auto, "ULAK_FORWARD_AUTO=true must forward");
        assert!(
            got.service.auto,
            "ULAK_SERVICE_AUTO=true must run the service"
        );
    }

    #[test]
    fn ulak_config_replaces_the_global_layer_and_the_project_still_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let global = tmp.path().join("global.toml");
        let pointed = tmp.path().join("pointed.toml");
        write(&global, "host = \"global\"\n[sync]\nmax_delete = 1\n");
        write(&pointed, "host = \"pointed\"\n[sync]\nmax_delete = 9\n");
        write(&home.join(PROJECT_CONFIG), "host = \"project\"\n");

        let got = load_layers_in(
            home,
            Some(&global),
            &env(&[("ULAK_CONFIG", pointed.to_str().unwrap())]),
        )
        .unwrap();
        assert_eq!(
            got.host.as_deref(),
            Some("project"),
            "the project layer still wins"
        );
        assert_eq!(
            got.sync.max_delete,
            DeleteBudget::Limit(9),
            "the pointed file replaced the global one"
        );
    }

    #[test]
    fn a_file_with_no_shared_history_is_sent_unless_told_to_hold() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        assert_eq!(
            load_layers_in(home, None, &BTreeMap::new())
                .unwrap()
                .sync
                .no_history,
            NoHistory::Send
        );
        write(
            &home.join(PROJECT_CONFIG),
            "[sync]\nno_history = \"hold\"\n",
        );
        assert_eq!(
            load_layers_in(home, None, &BTreeMap::new())
                .unwrap()
                .sync
                .no_history,
            NoHistory::Hold
        );
        let from_env =
            load_layers_in(home, None, &env(&[("ULAK_SYNC_NO_HISTORY", "send")])).unwrap();
        assert_eq!(from_env.sync.no_history, NoHistory::Send);
        let err = load_layers_in(home, None, &env(&[("ULAK_SYNC_NO_HISTORY", "maybe")]))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("ULAK_SYNC_NO_HISTORY") && err.contains("maybe"),
            "{err}"
        );
        assert_eq!(NoHistory::Send.to_string(), "send");
        assert_eq!(NoHistory::Hold.to_string(), "hold");
    }

    #[test]
    fn a_missing_ulak_config_is_refused_rather_than_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("nope.toml");
        let err = load_layers_in(
            tmp.path(),
            None,
            &env(&[("ULAK_CONFIG", missing.to_str().unwrap())]),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("ULAK_CONFIG") && err.contains("nope.toml"),
            "{err}"
        );
    }

    #[test]
    fn the_missing_host_refusal_names_the_variable_too() {
        let err = ui::flatten(&ssh_dest(&Config::default()).unwrap_err());
        assert!(err.contains("ULAK_HOST"), "{err}");
    }

    #[test]
    fn an_unlimited_budget_is_spelled_out_on_every_surface() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        write(
            &home.join(PROJECT_CONFIG),
            "[sync]\nmax_delete = \"unlimited\"\n",
        );
        let from_toml = load_layers_in(home, None, &BTreeMap::new()).unwrap();
        assert_eq!(from_toml.sync.max_delete, DeleteBudget::Unlimited);

        let from_env =
            load_layers_in(home, None, &env(&[("ULAK_SYNC_MAX_DELETE", "unlimited")])).unwrap();
        assert_eq!(from_env.sync.max_delete, DeleteBudget::Unlimited);

        assert_eq!(
            parse_delete_budget("unlimited").unwrap(),
            DeleteBudget::Unlimited
        );
        assert_eq!(parse_delete_budget("25").unwrap(), DeleteBudget::Limit(25));

        assert_eq!(DeleteBudget::Unlimited.to_string(), "unlimited");
        assert_eq!(DeleteBudget::Limit(25).to_string(), "25");
    }

    #[test]
    fn an_unlimited_budget_allows_any_count_and_a_limit_stops_at_its_own() {
        assert!(DeleteBudget::Unlimited.allows(1_000_000));
        assert!(DeleteBudget::Limit(25).allows(25));
        assert!(!DeleteBudget::Limit(25).allows(26));
        assert!(!DeleteBudget::Limit(0).allows(1));
    }

    #[test]
    fn a_budget_that_is_neither_a_number_nor_unlimited_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        write(
            &home.join(PROJECT_CONFIG),
            "[sync]\nmax_delete = \"lots\"\n",
        );
        let err = load_layers_in(home, None, &BTreeMap::new())
            .unwrap_err()
            .to_string();
        assert!(err.contains("not valid Ulak TOML"), "{err}");

        let err = load_layers_in(
            tmp.path().join("other").as_path(),
            None,
            &env(&[("ULAK_SYNC_MAX_DELETE", "lots")]),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("ULAK_SYNC_MAX_DELETE") && err.contains("`lots`"),
            "{err}"
        );

        assert!(parse_delete_budget("lots").is_err());
        assert!(parse_delete_budget("-1").is_err());
    }

    #[test]
    fn a_negative_budget_is_no_budget_at_all() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        write(&home.join(PROJECT_CONFIG), "[sync]\nmax_delete = -1\n");

        let err = load_layers_in(home, None, &BTreeMap::new())
            .unwrap_err()
            .to_string();
        assert!(err.contains("not valid Ulak TOML"), "{err}");
        assert!(err.contains("-1"), "{err}");
    }

    #[test]
    fn a_declared_workspace_identity_is_taken_as_this_machines_own() {
        assert_eq!(
            declared_workspace_uuid_in(&env(&[("ULAK_WORKSPACE_UUID", "9f2c-fixed")])).unwrap(),
            Some("9f2c-fixed".to_string())
        );
        assert_eq!(
            declared_workspace_uuid_in(&BTreeMap::new()).unwrap(),
            None,
            "unset must stay unset: the laptop still gets asked"
        );
        assert_eq!(
            declared_workspace_uuid_in(&env(&[("ULAK_WORKSPACE_UUID", "")])).unwrap(),
            None
        );
    }

    #[test]
    fn a_workspace_identity_with_whitespace_is_refused() {
        for bad in ["9f2c fixed", "9f2c\n", "\t9f2c"] {
            let err = declared_workspace_uuid_in(&env(&[("ULAK_WORKSPACE_UUID", bad)]))
                .unwrap_err()
                .to_string();
            assert!(err.contains("ULAK_WORKSPACE_UUID"), "{err}");
        }
    }

    #[test]
    fn each_variable_is_named_by_the_mechanical_rule() {
        for var in ENV_VARS {
            let Some(key) = var.key else { continue };
            let expected = format!("ULAK_{}", key.to_uppercase().replace('.', "_"));
            assert_eq!(var.name, expected, "{key} broke the naming rule");
        }
    }

    #[test]
    fn the_machine_switch_reads_the_environment_like_everything_else() {
        let tmp = tempfile::tempdir().unwrap();
        let pointed = tmp.path().join("pointed.toml");
        write(&pointed, "[service]\nauto = true\n");

        let on = machine_config_in(&env(&[("ULAK_CONFIG", pointed.to_str().unwrap())]));
        assert!(on.service.auto, "the relocated global layer must be read");

        let off = machine_config_in(&env(&[
            ("ULAK_CONFIG", pointed.to_str().unwrap()),
            ("ULAK_SERVICE_AUTO", "false"),
        ]));
        assert!(!off.service.auto, "the variable must win over that file");
    }

    #[test]
    fn a_bad_value_cannot_stop_the_machine_switch_from_answering() {
        let got = machine_config_in(&env(&[("ULAK_SERVICE_AUTO", "yes")]));
        assert!(got.service.auto, "the default must survive a bad value");
        assert!(
            load_layers_in(
                std::path::Path::new("/nonexistent"),
                None,
                &env(&[("ULAK_SERVICE_AUTO", "yes")])
            )
            .is_err(),
            "and the same value must still be refused where someone is watching"
        );
    }

    #[test]
    fn layers_merge_in_order() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        let global = tmp.path().join("global.toml");
        write(&root.join("compose.yaml"), "services: {}\n");
        write(&global, "[workspace]\nnamespace = \"global\"\n");
        write(
            &root.join(PROJECT_CONFIG),
            "[workspace]\nnamespace = \"team\"\n[sync]\nexclude = [\"node_modules\"]\nmax_delete = 10\n",
        );
        write(
            &root.join(LOCAL_CONFIG),
            "host = \"demo\"\n[workspace]\nnamespace = \"my-laptop\"\n[sync]\nmax_delete = 99\n",
        );

        let p = load_at(&root, Some(&global)).unwrap();
        assert_eq!(p.config.host.as_deref(), Some("demo"));
        assert_eq!(p.config.sync.exclude, vec!["node_modules"]);
        assert_eq!(p.config.sync.max_delete, DeleteBudget::Limit(99));
        assert_eq!(p.workspace_namespace(), "my-laptop");
        assert_eq!(p.config.sync.include, vec![".env"]);
        assert!(p.config.forward.auto);
    }

    #[test]
    fn the_layer_that_set_protect_or_the_forward_switch_is_the_one_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let project = home.join(PROJECT_CONFIG);
        write(
            &project,
            "[sync]\nprotect = [\"db/\"]\n[forward]\nauto = false\n",
        );

        let got = resolve_layers_in(home, None, &BTreeMap::new()).unwrap();
        assert_eq!(got.config.sync.protect, ["db/"]);
        assert!(!got.config.forward.auto);
        assert_eq!(got.won.of("sync.protect"), Source::File(project.clone()));
        assert_eq!(got.won.of("forward.auto"), Source::File(project));
        assert_eq!(
            got.won.of("sync.exclude"),
            Source::Default,
            "a key no layer touched must still say so"
        );
    }

    #[test]
    fn a_later_layer_replaces_the_whole_remap_and_is_named_for_it() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let project = home.join(PROJECT_CONFIG);
        let local = home.join(LOCAL_CONFIG);
        write(
            &project,
            "[forward]\nremap = { \"5432\" = 15432, 3000 = 13000 }\n",
        );

        let got = resolve_layers_in(home, None, &BTreeMap::new()).unwrap();
        assert_eq!(
            got.config.forward.remap,
            BTreeMap::from([(3000, 13000), (5432, 15432)])
        );
        assert_eq!(got.won.of("forward.remap"), Source::File(project.clone()));
        assert!(got.config.forward.auto, "a remap leaves the switch alone");
        assert_eq!(got.won.of("forward.auto"), Source::Default);

        write(&local, "[forward]\nremap = { 8080 = 18080 }\n");
        let got = resolve_layers_in(home, None, &BTreeMap::new()).unwrap();
        assert_eq!(
            got.config.forward.remap,
            BTreeMap::from([(8080, 18080)]),
            "the later layer's map replaces, it does not merge"
        );
        assert_eq!(got.won.of("forward.remap"), Source::File(local.clone()));

        write(&local, "[forward]\nremap = {}\n");
        let got = resolve_layers_in(home, None, &BTreeMap::new()).unwrap();
        assert!(
            got.config.forward.remap.is_empty(),
            "an empty table is how a checkout drops the project's remap"
        );

        let got = resolve_layers_in(
            home,
            None,
            &env(&[("ULAK_FORWARD_REMAP", "5432:15432\n 3000 : 3001 \n")]),
        )
        .unwrap();
        assert_eq!(
            got.config.forward.remap,
            BTreeMap::from([(3000, 3001), (5432, 15432)])
        );
        assert_eq!(
            got.won.of("forward.remap"),
            Source::Env("ULAK_FORWARD_REMAP")
        );
    }

    #[test]
    fn a_remap_that_cannot_be_bound_is_refused_while_the_file_is_read() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let refused = |toml: &str, why: &str| {
            write(&home.join(PROJECT_CONFIG), toml);
            let err = load_layers_in(home, None, &BTreeMap::new())
                .expect_err(&format!("{toml} must be refused"));
            let said = ui::flatten(&err);
            assert!(said.contains("is not valid Ulak TOML"), "{said}");
            assert!(said.contains(why), "{toml}: {said}");
        };
        refused(
            "[forward]\nremap = { 0 = 15432 }\n",
            "`0` is not a server port",
        );
        refused(
            "[forward]\nremap = { \"db\" = 15432 }\n",
            "`db` is not a server port",
        );
        refused(
            "[forward]\nremap = { \"9000-9002\" = 19000 }\n",
            "is not a server port",
        );
        refused(
            "[forward]\nremap = { 70000 = 15432 }\n",
            "`70000` is not a server port",
        );
        refused(
            "[forward]\nremap = { 5432 = 0 }\n",
            "maps to `0`, which is not a local port",
        );
        refused(
            "[forward]\nremap = { 5432 = -1 }\n",
            "maps to `-1`, which is not a local port",
        );
        refused("[forward]\nremap = { 5432 = 65536 }\n", "maps to `65536`");
        refused(
            "[forward]\nremap = { 5432 = 15000, 3000 = 15000 }\n",
            "server ports 3000 and 5432 both map to local port 15000",
        );
        refused(
            "[forward]\nremap = { \"05432\" = 15432, 5432 = 15432 }\n",
            "server port 5432 is mapped twice",
        );
        refused("[forward]\nremap = [\"5432:15432\"]\n", "remap");

        write(
            &home.join(PROJECT_CONFIG),
            "[forward]\nremap = { 65535 = 1, 8080 = 8080 }\n",
        );
        let got = load_layers_in(home, None, &BTreeMap::new()).unwrap();
        assert_eq!(
            got.forward.remap,
            BTreeMap::from([(8080, 8080), (65535, 1)])
        );
    }

    #[test]
    fn a_remap_variable_that_is_not_server_colon_local_is_refused_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        for (raw, why) in [
            ("5432", "`5432` has no `:`"),
            ("5432=15432", "has no `:`"),
            ("db:15432", "`db` is not a server port"),
            ("5432:0", "maps to `0`"),
            ("5432:1\n3000:1", "both map to local port 1"),
            ("5432:1\n5432:2", "server port 5432 is mapped twice"),
        ] {
            let err = load_layers_in(tmp.path(), None, &env(&[("ULAK_FORWARD_REMAP", raw)]))
                .expect_err(raw);
            let said = ui::flatten(&err);
            assert!(
                said.contains("ULAK_FORWARD_REMAP is not a port remap"),
                "{said}"
            );
            assert!(said.contains(why), "{raw}: {said}");
            assert!(said.contains("ULAK_FORWARD_REMAP=5432:15432"), "{said}");
        }
    }

    #[test]
    fn extra_and_reverse_read_both_spellings_and_a_later_layer_replaces_them() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let project = home.join(PROJECT_CONFIG);
        let local = home.join(LOCAL_CONFIG);
        write(
            &project,
            "[forward]\nextra = [\"18080:8080\", 9000]\nreverse = [9003, \"18000:8000\"]\n",
        );
        let got = resolve_layers_in(home, None, &BTreeMap::new()).unwrap();
        assert_eq!(
            got.config.forward.extra,
            [
                ExtraPort {
                    local: None,
                    remote: 9000
                },
                ExtraPort {
                    local: Some(18080),
                    remote: 8080
                },
            ]
        );
        assert_eq!(
            got.config.forward.reverse,
            [
                ReversePort {
                    remote: 9003,
                    local: 9003
                },
                ReversePort {
                    remote: 18000,
                    local: 8000
                },
            ]
        );
        assert_eq!(got.won.of("forward.extra"), Source::File(project.clone()));
        assert_eq!(got.won.of("forward.reverse"), Source::File(project.clone()));
        assert_eq!(got.won.of("forward.remap"), Source::Default);

        write(&local, "[forward]\nextra = []\n");
        let got = resolve_layers_in(home, None, &BTreeMap::new()).unwrap();
        assert!(got.config.forward.extra.is_empty(), "an empty list clears");
        assert_eq!(got.won.of("forward.extra"), Source::File(local.clone()));
        assert_eq!(
            got.config.forward.reverse.len(),
            2,
            "a layer that sets only extra leaves reverse alone"
        );

        let got = resolve_layers_in(
            home,
            None,
            &env(&[
                ("ULAK_FORWARD_EXTRA", "8080\n 18081:8081 \n"),
                ("ULAK_FORWARD_REVERSE", "19003:9003"),
            ]),
        )
        .unwrap();
        assert_eq!(
            got.config.forward.extra,
            [
                ExtraPort {
                    local: None,
                    remote: 8080
                },
                ExtraPort {
                    local: Some(18081),
                    remote: 8081
                },
            ]
        );
        assert_eq!(
            got.config.forward.reverse,
            [ReversePort {
                remote: 19003,
                local: 9003
            }]
        );
        assert_eq!(
            got.won.of("forward.reverse"),
            Source::Env("ULAK_FORWARD_REVERSE")
        );
        assert_eq!(
            got.config.forward.extra[1].to_string(),
            "18081:8081",
            "read back in the spelling it was written in"
        );
    }

    #[test]
    fn a_port_list_entry_that_cannot_be_bound_is_refused_while_the_file_is_read() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let refused = |toml: &str, why: &str| {
            write(&home.join(PROJECT_CONFIG), toml);
            let err = load_layers_in(home, None, &BTreeMap::new())
                .expect_err(&format!("{toml} must be refused"));
            let said = ui::flatten(&err);
            assert!(said.contains("is not valid Ulak TOML"), "{said}");
            assert!(said.contains(why), "{toml}: {said}");
        };
        refused(
            "[forward]\nextra = [0]\n",
            "forward.extra: `0` is not a port from 1 to 65535",
        );
        refused("[forward]\nextra = [70000]\n", "`70000` is not a port");
        refused("[forward]\nextra = [-1]\n", "`-1` is not a port");
        refused("[forward]\nextra = [\"web\"]\n", "`web` is not a port");
        refused(
            "[forward]\nextra = [\"8080-8090\"]\n",
            "`8080-8090` is not a port",
        );
        refused(
            "[forward]\nextra = [\"18080:0\"]\n",
            "`18080:0` is not two ports",
        );
        refused(
            "[forward]\nextra = [\"0.0.0.0:8080:8080\"]\n",
            "names an address — Ulak always binds 127.0.0.1",
        );
        refused(
            "[forward]\nextra = [\"8080\", 8080]\n",
            "local port 8080 is listed twice",
        );
        refused(
            "[forward]\nextra = [\"8080\", \"8080:9000\"]\n",
            "`8080` and `8080:9000` both bind local port 8080",
        );
        refused("[forward]\nextra = \"8080\"\n", "extra");
        refused(
            "[forward]\nreverse = [\"0:9003\"]\n",
            "forward.reverse: `0:9003` is not two ports",
        );
        refused(
            "[forward]\nreverse = [\"127.0.0.1:9003:9003\"]\n",
            "names an address",
        );
        refused(
            "[forward]\nreverse = [9003, \"9003:9003\"]\n",
            "server port 9003 is listed twice",
        );
        refused(
            "[forward]\nreverse = [\"9003:9003\", \"9003:9004\"]\n",
            "`9003` and `9003:9004` both bind server port 9003",
        );
        refused("[forward]\nrevers = [9003]\n", "revers");

        write(
            &home.join(PROJECT_CONFIG),
            "[forward]\nextra = [\"65535\", \"18080:8080\", \"8080\"]\nreverse = [\"9003:1\", \"9004:1\"]\n",
        );
        let got = load_layers_in(home, None, &BTreeMap::new()).unwrap();
        assert_eq!(got.forward.extra.len(), 3);
        assert_eq!(got.forward.reverse.len(), 2);
    }

    #[test]
    fn a_port_list_variable_that_is_not_one_entry_per_line_is_refused_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        for (name, raw, why) in [
            (
                "ULAK_FORWARD_EXTRA",
                "8080,9000",
                "`8080,9000` is not a port",
            ),
            (
                "ULAK_FORWARD_EXTRA",
                "8080 9000",
                "`8080 9000` is not a port",
            ),
            ("ULAK_FORWARD_EXTRA", "8080\n8080", "listed twice"),
            (
                "ULAK_FORWARD_REVERSE",
                "9003:x",
                "`9003:x` is not two ports",
            ),
            (
                "ULAK_FORWARD_REVERSE",
                "9003\n9003:1",
                "both bind server port 9003",
            ),
        ] {
            let err = load_layers_in(tmp.path(), None, &env(&[(name, raw)])).expect_err(raw);
            let said = ui::flatten(&err);
            assert!(
                said.contains(&format!("{name} is not a port list")),
                "{said}"
            );
            assert!(said.contains(why), "{raw}: {said}");
            assert!(said.contains("one entry per line"), "{said}");
        }
    }

    #[test]
    fn automatic_namespaces_are_stable_per_client_and_distinct_between_clients() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();

        let a1 = automatic_namespace_in(first.path()).unwrap();
        let a2 = automatic_namespace_in(first.path()).unwrap();
        let b = automatic_namespace_in(second.path()).unwrap();

        assert_eq!(a1, a2, "one client must keep the namespace it minted");
        assert_ne!(
            a1, b,
            "independent local state roots are independent clients"
        );
        assert!(a1.starts_with("client-"));
        assert!(namespace_is_valid(&a1));

        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(first.path().join("client/namespace"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "the client namespace is private state");
    }

    #[test]
    fn a_damaged_automatic_namespace_is_never_silently_replaced() {
        let state = tempfile::tempdir().unwrap();
        let dir = state.path().join("client");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("namespace"), b"not/a/segment").unwrap();

        let err = automatic_namespace_in(state.path()).unwrap_err();
        assert!(err.to_string().contains("is invalid"));
        assert_eq!(
            std::fs::read(dir.join("namespace")).unwrap(),
            b"not/a/segment",
            "replacing the value would orphan the old remote workspace"
        );
    }

    #[test]
    fn namespace_and_path_are_both_part_of_the_workspace_key() {
        let path = Path::new("/srv/same/compose.yaml");
        let alice = WorkspaceKey::from_namespace("alice", path).unwrap();
        let alice_again = WorkspaceKey::from_namespace("alice", path).unwrap();
        let bob = WorkspaceKey::from_namespace("bob", path).unwrap();
        let elsewhere =
            WorkspaceKey::from_namespace("alice", Path::new("/srv/other/compose.yaml")).unwrap();

        assert_eq!(alice, alice_again);
        assert_ne!(alice.id(), bob.id());
        assert_ne!(alice.id(), elsewhere.id());
        assert_eq!(alice.id().len(), 32, "the full FNV-128 locator is kept");
    }

    #[test]
    fn workspace_state_is_partitioned_by_destination() {
        let workspace =
            WorkspaceKey::from_namespace("alice", Path::new("/srv/same/compose.yaml")).unwrap();
        let a = workspace.state_key("server-a");
        let a_again = workspace.state_key("server-a");
        let b = workspace.state_key("server-b");

        assert_eq!(a, a_again);
        assert_ne!(a.destination_id(), b.destination_id());
        assert_eq!(a.workspace_id(), workspace.id());
    }

    #[test]
    fn namespace_is_a_safe_unambiguous_directory_segment() {
        for valid in ["a", "7", "alice-laptop", "agent_2", "a123"] {
            assert!(configured_namespace(valid).is_ok(), "{valid:?}");
        }
        for invalid in [
            "",
            "Alice",
            "a/B",
            "a b",
            "-leading",
            "_leading",
            "ümlaut",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            assert!(configured_namespace(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn a_workspace_namespace_never_changes_dockers_project_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("api");
        write(&root.join("compose.yaml"), "services: {}\n");
        let global = tmp.path().join("global.toml");
        write(&global, "[workspace]\nnamespace = \"alice\"\n");

        let project = load_at(&root, Some(&global)).unwrap();
        assert_eq!(project.workspace_namespace(), "alice");
        assert_eq!(project.compose_identity(), "api");
    }

    #[test]
    fn only_a_historical_stack_or_an_explicit_flag_pins_model_resolution() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("api");
        write(&root.join("compose.yaml"), "name: current\nservices: {}\n");

        let mut ordinary = load_at(&root, None).unwrap();
        assert_eq!(ordinary.compose_model_project_name(), None);
        ordinary.pin_existing_stack("server", "historical");
        assert_eq!(ordinary.compose_identity(), "historical");
        assert_eq!(
            ordinary.compose_model_project_name(),
            Some("historical"),
            "a rebuilt service job must override the now-current name source"
        );

        let argv = ["-p".to_string(), "typed".to_string()];
        let inv = Invocation::capture_in(&root, &argv, BTreeMap::new()).unwrap();
        let explicit = Project::load_with_global(inv, None).unwrap();
        assert_eq!(explicit.compose_model_project_name(), Some("typed"));
    }

    #[test]
    fn a_live_stack_keeps_the_workspace_namespace_it_declared() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("api");
        write(&root.join("compose.yaml"), "services: {}\n");
        write(
            &root.join(LOCAL_CONFIG),
            "[workspace]\nnamespace = \"new-client\"\n",
        );
        let inv = Invocation::capture_in(&root, &[], BTreeMap::new()).unwrap();
        let pinned =
            WorkspaceKey::from_namespace("old-client", inv.workspace_identity_path()).unwrap();

        let project =
            Project::load_with_global_and_key(inv, None, Some((pinned, "pinned-host"))).unwrap();
        assert_eq!(project.workspace_namespace(), "old-client");
    }

    #[test]
    fn config_home_is_inherited_from_an_ancestor() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().canonicalize().unwrap().join("repo");
        write(&repo.join(PROJECT_CONFIG), "[sync]\nmax_delete = 7\n");
        write(&repo.join("stack/compose.yaml"), "services: {}\n");

        let p = load_at(&repo.join("stack"), None).unwrap();
        assert_eq!(p.config_home, repo);
        assert_eq!(p.inv.project_dir, repo.join("stack"));
        assert_eq!(p.name, "stack");
        assert_eq!(p.config.sync.max_delete, DeleteBudget::Limit(7));
    }

    #[test]
    fn a_narrower_model_keeps_the_wider_layout_and_its_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let repo = root.join("repo");
        write(&repo.join("compose.yaml"), "services: {}\n");
        write(
            &repo.join(PROJECT_CONFIG),
            "[sync]\nprotect = [\"data/\", \"../web/uploads/\"]\nexclude = [\"/secret.txt\"]\n",
        );
        let narrow = || crate::footprint::Footprint {
            anchor: repo.clone(),
            entries: Vec::new(),
            server_refs: Vec::new(),
            whole_anchor: false,
            contexts: Vec::new(),
            pinned: Vec::new(),
            model_json: String::new(),
        };
        type Adopt = fn(&mut Project, &mut crate::footprint::Footprint);
        let doors: [(&str, Adopt); 2] = [
            ("adopt", Project::adopt),
            ("adopt_existing_stack", Project::adopt_existing_stack),
        ];

        let workspace = load_at(&repo, None).unwrap().workspace_id().to_string();
        crate::invocation::forget_workspace(&workspace);
        for (door, adopt) in doors {
            let mut project = load_at(&repo, None).unwrap();
            adopt(&mut project, &mut narrow());
            assert_eq!(project.anchor, repo, "{door}: nothing recorded yet");
            assert_eq!(project.sync_rules().protect, ["data"], "{door}");
        }

        crate::invocation::record_anchor(&workspace, &root);
        for (door, adopt) in doors {
            let mut project = load_at(&repo, None).unwrap();
            let mut fp = narrow();
            adopt(&mut project, &mut fp);
            assert_eq!(project.anchor, root, "{door}");
            assert_eq!(
                fp.anchor, root,
                "{door}: the footprint lays out the same way"
            );
            let rules = project.sync_rules();
            assert_eq!(rules.protect, ["repo/data", "web/uploads"], "{door}");
            assert_eq!(rules.exclude, ["/repo/secret.txt", "!/repo/"], "{door}");
            assert_eq!(project.config.sync.protect, ["data/", "../web/uploads/"]);
        }
        crate::invocation::forget_workspace(&workspace);
    }

    #[test]
    fn the_global_layer_is_wherever_ulak_config_points() {
        let default = Some(PathBuf::from("/home/me/.config/ulak/config.toml"));
        assert_eq!(
            global_layer_path_in(default.clone(), &env(&[("ULAK_CONFIG", "/etc/ulak.toml")])),
            Some(PathBuf::from("/etc/ulak.toml"))
        );
        assert_eq!(
            global_layer_path_in(default.clone(), &env(&[("ULAK_CONFIG", "")])),
            default
        );
        assert_eq!(global_layer_path_in(default.clone(), &env(&[])), default);
    }

    #[test]
    fn without_any_config_the_project_dir_is_the_config_home() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("proj");
        write(&root.join("compose.yaml"), "services: {}\n");
        let p = load_at(&root, None).unwrap();
        assert_eq!(p.config_home, root);
    }

    #[test]
    fn a_manual_config_is_a_workspace_without_compose() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("proj");
        write(&root.join(PROJECT_CONFIG), "[sync]\nmax_delete = 7\n");
        write(&root.join(LOCAL_CONFIG), "host = \"buildbox\"\n");

        let workspace = Workspace::load(root.clone(), root.clone(), None).unwrap();

        assert_eq!(workspace.root, root);
        assert_eq!(workspace.config.sync.max_delete, DeleteBudget::Limit(7));
        assert_eq!(workspace.ssh_dest().unwrap(), "buildbox");
        let id = workspace.workspace_id().to_string();
        let project = workspace.clone().into_project(workspace.root.clone());
        assert_eq!(id, project.workspace_id());
    }

    #[test]
    fn the_service_switch_is_read_from_the_global_layer_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        write(&root.join("compose.yaml"), "services: {}\n");

        assert!(load_at(&root, None).unwrap().config.service.auto);

        let global = tmp.path().join("global.toml");
        write(&global, "[service]\nauto = false\nnotify = false\n");
        let p = load_at(&root, Some(&global)).unwrap();
        assert!(!p.config.service.auto);
        assert!(!p.config.service.notify);

        write(&root.join(PROJECT_CONFIG), "[service]\nauto = false\n");
        let p = load_at(&root, None).unwrap();
        assert!(
            p.config.service.auto,
            "a project layer must not steer the service"
        );
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        write(&root.join("compose.yaml"), "services: {}\n");
        write(&root.join(PROJECT_CONFIG), "[sink]\nexclude = []\n");
        let err = load_at(&root, None).unwrap_err();
        assert!(err.to_string().contains("not valid Ulak TOML"));
    }

    #[test]
    fn host_uses_the_normal_cascade_and_is_passed_to_ssh_directly() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        write(&root.join("compose.yaml"), "services: {}\n");
        let global = tmp.path().join("home-config.toml");
        write(&global, "host = \"default-box\"\n");
        write(&root.join(PROJECT_CONFIG), "host = \"team-box\"\n");
        write(&root.join(LOCAL_CONFIG), "host = \"me@dev-box\"\n");

        let p = load_at(&root, Some(&global)).unwrap();
        assert_eq!(p.ssh_dest().unwrap(), "me@dev-box");

        std::fs::remove_file(root.join(LOCAL_CONFIG)).unwrap();
        let p = load_at(&root, Some(&global)).unwrap();
        assert_eq!(p.ssh_dest().unwrap(), "team-box");

        std::fs::remove_file(root.join(PROJECT_CONFIG)).unwrap();
        let p = load_at(&root, Some(&global)).unwrap();
        assert_eq!(p.ssh_dest().unwrap(), "default-box");
    }

    #[test]
    fn an_empty_host_is_not_a_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        write(&root.join("compose.yaml"), "services: {}\n");
        write(&root.join(PROJECT_CONFIG), "host = \"   \"\n");

        let err = load_at(&root, None).unwrap().ssh_dest().unwrap_err();
        assert!(err.to_string().contains("SSH host is empty"));
    }

    #[test]
    fn a_host_cannot_become_an_ssh_or_rsync_option() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        write(&root.join("compose.yaml"), "services: {}\n");

        for host in [
            "-oProxyCommand=anything",
            "user@-oProxyCommand=anything",
            "server -o anything",
            "server\nother",
            "user@",
            "@server",
            "one@two@server",
        ] {
            write(
                &root.join(PROJECT_CONFIG),
                &format!("host = {}\n", toml::Value::String(host.to_string())),
            );
            let err = load_at(&root, None).unwrap().ssh_dest().unwrap_err();
            assert!(
                err.to_string().contains("not a valid destination"),
                "{host:?} must be rejected: {err}"
            );
        }
    }

    #[test]
    fn names_are_sanitized() {
        assert_eq!(sanitize_name("My Project!"), "my-project");
        for (dir, docker_says) in [
            ("UPPER", "upper"),
            ("Weird_Dir.Name", "weird_dirname"),
            ("my project", "myproject"),
            ("a@b#c", "abc"),
            ("ÜST.dizin", "stdizin"),
            ("-leading", "leading"),
            ("_under", "under"),
            ("123start", "123start"),
            ("...", ""),
        ] {
            assert_eq!(docker_project_name(dir), docker_says, "directory {dir:?}");
        }
        assert_eq!(sanitize_name("Ünïcøde Prøject"), "n-c-de-pr-ject");
        assert_eq!(sanitize_name("..."), "project");
    }

    #[test]
    fn the_global_config_switch_says_yes_by_default_and_takes_both_words() {
        assert!(global_config_auto_in(&BTreeMap::new()));
        assert!(global_config_auto_in(&env(&[(
            "ULAK_GLOBAL_CONFIG_AUTO",
            "true"
        )])));
        assert!(!global_config_auto_in(&env(&[(
            "ULAK_GLOBAL_CONFIG_AUTO",
            "false"
        )])));
    }

    #[test]
    fn a_relocated_global_layer_is_never_seeded() {
        assert!(!global_config_auto_in(&env(&[(
            "ULAK_CONFIG",
            "/somewhere/else.toml"
        )])));
    }

    #[test]
    fn a_typo_in_the_global_config_switch_is_refused_by_the_next_command() {
        let tmp = tempfile::tempdir().unwrap();
        let typo = env(&[("ULAK_GLOBAL_CONFIG_AUTO", "no")]);

        let err = load_layers_in(tmp.path(), None, &typo).unwrap_err();

        let said = ui::flatten(&err);
        assert!(said.contains("ULAK_GLOBAL_CONFIG_AUTO"), "{said}");
        assert!(
            global_config_auto_in(&typo),
            "the pre-command read keeps the default instead of refusing"
        );
    }
}
