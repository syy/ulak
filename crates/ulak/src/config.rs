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

/// One raw TOML layer; every field optional so merge stays trivial.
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

/// `[profiles.<name>]` tables: named servers a command selects with
/// `--server-profile <name>` or `ULAK_PROFILE`. Only the settings that
/// belong to a SERVER are accepted — its host, how a push treats it, and
/// whether its ports come home. A workspace namespace, ignore lists and
/// `[service]` describe the checkout or the machine, never the server, so
/// a profile carrying them is refused by `deny_unknown_fields` while the
/// file is read.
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

/// The `[profiles]` table, its names validated while the file is read for
/// `Remap`'s reason: a name is typed after a flag and pasted back from
/// Ulak's own suggestions, so it must survive a shell unquoted.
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

/// One setting a profile carries, with the file that wrote it: profiles
/// merge field by field across the layers like everything else, so a
/// checkout's `ulak.local.toml` can change one profile's host alone.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Sourced<T> {
    pub value: T,
    pub from: PathBuf,
}

/// One named profile after the three files are merged.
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

/// The profile this command runs under, once it was found and applied.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveProfile {
    pub name: String,
    /// `Flag` for `--server-profile`, `Env` for `ULAK_PROFILE`.
    pub(crate) from: Source,
}

impl ProfileCfg {
    /// The server this profile names, if it names one.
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

/// What a push does with a file that differs on both ends while no content
/// was ever recorded as common to them — no shared history: a wiped state directory, a CI
/// runner declaring its workspace, a second machine on one workspace, the
/// first sync after an upgrade. `Send` sends this machine's copy, as every
/// version before content records did, and names each file it did that
/// to; `Hold` keeps both copies and reports the conflict, which a runner
/// without a human can never resolve. Every file WITH a record keeps the
/// conflict rule whatever this says — baseline.rs owns that rule.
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

/// How many server-side deletions one sync may make without asking.
///
/// `unlimited` is a NAME, not a number chosen to be big enough. Reaching
/// the same place by writing 999999999 buried a real decision inside a
/// value that reads like a typo, and nothing downstream could tell the
/// two apart. Because it IS a decision, every surface that shows the
/// budget shows this one too: it must never be quietly in effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteBudget {
    Limit(u64),
    Unlimited,
}

impl DeleteBudget {
    /// Whether `count` deletions may proceed without asking a human.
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

/// Hand-written so a bad word is refused while the file is being read,
/// where it becomes the same "is not valid Ulak TOML" refusal every other
/// type error gets, instead of surviving as far as a sync.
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

/// `[forward] remap`: a server's published port → the local port its
/// tunnel binds on 127.0.0.1, for the port this machine already uses
/// (a local Postgres on 5432, a dev server on 3000).
///
/// Validated while the file is read, for `DeleteBudget`'s reason: a port
/// that cannot be bound, or two server ports aimed at one local port,
/// becomes the same "is not valid Ulak TOML" refusal as any other type
/// error rather than a tunnel that fails to open minutes later in the
/// service's log.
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

/// The one judge of a remap, for the TOML table and `ULAK_FORWARD_REMAP`
/// alike, so the two surfaces cannot disagree about what a port is.
/// Answers the reason in words; each caller wraps it in its own refusal.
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

/// One `[forward] extra` entry: a server port Compose does not publish
/// (a `network_mode: host` service, a sidecar's admin UI), brought home
/// to 127.0.0.1. `local: None` is the bare `"8080"` spelling — the same
/// number on this machine unless `[forward] remap` moves it; a spelled
/// `"18080:8080"` already chose its local port and no remap applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExtraPort {
    pub local: Option<u16>,
    pub remote: u16,
}

impl ExtraPort {
    /// The local port it binds when no remap applies.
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

/// One `[forward] reverse` entry: the server's 127.0.0.1:`remote` carried
/// back to this machine's 127.0.0.1:`local` (`ssh -R`), for a webhook
/// receiver, a debugger or a model running here. The server end is always
/// its loopback; `forward.rs` owns why.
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

/// A list entry as TOML may write it: `8080` or `"18080:8080"`.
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

/// `[forward] extra`, validated while the file is read for `Remap`'s
/// reason.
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

/// `[forward] reverse`, validated while the file is read.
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

/// `PORT` or `BIND:TARGET`, for both lists: the first number is the one
/// that listens. Answers `(first, second)`; a bare port has no second.
/// No address — the listening end is always 127.0.0.1, so
/// an `IP:BIND:TARGET` spelling would promise a binding Ulak never makes.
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

/// The one judge of `[forward] extra`, for the TOML list and
/// `ULAK_FORWARD_EXTRA` alike. Sorted, so `ulak config` and the plan read
/// the same however the list was typed.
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

/// The one judge of `[forward] reverse`, for the TOML list and
/// `ULAK_FORWARD_REVERSE` alike. Two entries may share a local target;
/// two cannot share a server port, since only one can bind it.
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

/// A TCP port as a person writes one: digits only, 1..=65535. No sign,
/// no whitespace and no range — a remap names one published port.
fn port_number(raw: &str) -> Option<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u16>().ok().filter(|p| *p != 0)
}

/// The background service's own settings. Measured before this existed:
/// writing the very line the docs recommended (`[service] auto = false`)
/// made `deny_unknown_fields` reject the file, and status / doctor /
/// sync / clean ALL exited 1 with "unknown field `service`". The main
/// switch for a service must never be the thing that breaks the CLI.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawService {
    auto: Option<bool>,
    notify: Option<bool>,
}

/// Merged, defaulted view the rest of the program consumes.
#[derive(Debug, Clone)]
pub struct Config {
    pub host: Option<String>,
    pub workspace: WorkspaceCfg,
    pub sync: SyncCfg,
    pub forward: ForwardCfg,
    pub service: ServiceCfg,
    /// Every `[profiles.<name>]`, merged field by field across the files.
    pub(crate) profiles: BTreeMap<String, ProfileCfg>,
    /// The profile this command selected, already applied above.
    pub profile: Option<ActiveProfile>,
}

#[derive(Debug, Clone, Default)]
pub struct WorkspaceCfg {
    /// `None` means use this client's persistent automatic namespace.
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
    /// Server published port → local port. Empty: every port comes home
    /// on its own number. Validated (`remap_from`): every port is 1..=65535
    /// and no two server ports share a local one.
    pub remap: BTreeMap<u16, u16>,
    /// Server ports Compose does not publish, brought home anyway; sorted
    /// by local port, no two binding one (`extra_from`).
    pub extra: Vec<ExtraPort>,
    /// Server loopback ports carried back to this machine (`ssh -R`);
    /// sorted by server port, no two binding one (`reverse_from`).
    pub reverse: Vec<ReversePort>,
}

#[derive(Debug, Clone)]
pub struct ServiceCfg {
    /// Master switch. `false` means ulak never runs anything in the
    /// background for you — every command still works by hand.
    pub auto: bool,
    /// Parsed and deliberately unread. It was going to gate a desktop
    /// notification; measured instead that `status.json` had exactly ONE
    /// reader, so the service's silence was not a missing CHANNEL but a
    /// missing sentence in the commands already being typed. That is
    /// where trouble is reported now — no `osascript`, no permission
    /// prompt, no dedup against a flapping link.
    ///
    /// It keeps parsing because removing it would make
    /// `deny_unknown_fields` reject a config that has the line, which is
    /// exactly the trap it would be walking into: the main switch for a
    /// service must never be the thing that breaks the CLI.
    pub notify: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            host: None,
            workspace: WorkspaceCfg::default(),
            sync: SyncCfg {
                exclude: vec![],
                // The project's own `.env` and every env file compose
                // insists on are footprint entries, but an optional one —
                // an `include:`d file's own `.env`, an `env_file` with
                // `required: false` — is not, and a build context's
                // `.dockerignore` usually lists `.env`. Kept unless the
                // user overrides; it outranks an exclude like any include.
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
    /// `global` is true only for ~/.config/ulak/config.toml. Most
    /// settings use the ordinary cascade; the background service switch
    /// remains machine-wide and is therefore read only from that layer.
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
            // The whole map, like a list: merging entries across layers
            // would leave a checkout unable to drop a project's remap.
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
        // Whether this MACHINE runs a background service is not a
        // per-project decision. Ignoring it silently would be its own
        // trap, so a project layer that carries [service] is told.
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

/// The namespace and locator that together name one transported workspace.
///
/// The namespace separates clients which happen to use the same SSH account
/// and absolute checkout path. The id separates checkouts within one client.
/// Docker's stack identity is deliberately absent: it is destination plus
/// Compose project name, and changing that would stop Ulak being a drop-in
/// Docker client.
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

/// Local receipts for one transported workspace on one SSH destination.
///
/// The remote locator deliberately remains destination-independent: two
/// servers have separate filesystems already. Local deletion ownership does
/// not. A receipt from one server must never retire a claim on another, so
/// every sync fact uses this composite key while the checkout-wide lock and
/// manifest UUID continue to use `WorkspaceKey` alone.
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

/// Resolve the automatic namespace below an explicit root so unit tests do
/// not race process-wide HOME or XDG_STATE_HOME variables.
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

    // Separate Ulak processes can discover a fresh state root together. The
    // OS lock makes mint + atomic rename one decision, so both remember the
    // same namespace instead of racing two valid answers into the file.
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

    /// A `docker build` / `docker run` context, which speaks no Compose
    /// at all — so the identity is the workspace's own name and no
    /// model will ever refine it.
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

/// Where one command's Docker work goes, and what that displaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    /// Handed to OpenSSH and rsync: the pin when there is one, else the
    /// config cascade.
    pub dest: String,
    /// The config cascade's own answer, where a pin overrode it.
    pub drift: Option<DestinationDrift>,
}

/// What the merged config answers instead, where a pin displaced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DestinationDrift {
    /// The layers now name a different server.
    Configured(String),
    /// The layers name no server at all any more. Not a disagreement:
    /// nothing else claims to know where the stack lives.
    Unconfigured,
}

/// A located project: the canonical invocation + the merged config.
///
/// The prototype called this "the project root" and meant a directory
/// tree. There is no such tree any more — a compose project is the SET
/// of paths its files reference, so what stays here is the invocation
/// that names those files and the config that governs them.
#[derive(Debug, Clone)]
pub struct Project {
    pub inv: Invocation,
    /// Directory whose `ulak*.toml` were merged. Usually the
    /// project directory; for a monorepo it may be an ancestor.
    pub config_home: PathBuf,
    /// Deepest common ancestor of everything that must reach the server,
    /// or the wider anchor the workspace already records
    /// (`Footprint::settle_anchor`, through `adopt`).
    /// The remote workspace reproduces layout relative to this, never its contents —
    /// what actually travels is the footprint (F2).
    pub anchor: PathBuf,
    /// Sanitized project name (compose-safe: lowercase, [a-z0-9_-]).
    /// Names the remote workspace DIRECTORY, not the compose project —
    /// see `config::docker_project_name` for why those are two answers.
    pub name: String,
    /// The compose project this invocation addresses.
    ///
    /// Set twice, exactly like `anchor` beside it: `load_with_global`
    /// puts docker's rungs 1, 2 and 5 in, which is all argv and the
    /// environment can say, and `bind_located` replaces it with what the
    /// server's own `docker compose config` decided — the same cascade,
    /// including the two rungs that live inside files this crate does
    /// not open. A route that never reaches a server keeps the first
    /// answer, and it is the same rung computed the same way.
    pub identity: String,
    /// The daemon and Docker project a declared stack already addresses.
    /// `None` is the ordinary CLI path, where current inputs answer both.
    pub(crate) stack_pin: Option<StackPin>,
    pub config: Config,
    pub(crate) workspace_key: WorkspaceKey,
}

impl Project {
    /// Capture the invocation, then load and merge all three config
    /// layers. `argv` is compose-style (globals first); ulak's own
    /// commands pass the globals typed before the command, which is
    /// often empty.
    pub fn locate(argv: &[String]) -> Result<Project> {
        let inv = Invocation::capture(argv)?;
        let project = Self::load_with_global(inv, global_config_path().as_deref())?;
        // Ordinary explicit/discovered project selection binds its audit
        // trail here. Management recovery must validate and choose among
        // declarations first, then activates its chosen project itself.
        crate::audit::set_context(project.workspace_id());
        Ok(project)
    }

    /// The same project, from an invocation the caller already holds.
    ///
    /// The service is not standing in anyone's directory — it rebuilds the
    /// invocation from `desired.json` — and management selection may need to
    /// inspect a discovered answer before accepting it. Neither can go
    /// through `locate`, which captures and activates immediately. Audit
    /// ownership stays with the caller: the service keeps its fleet-wide
    /// trail; management activates only after its boundary check.
    pub fn locate_from(inv: Invocation) -> Result<Project> {
        Self::load_with_global(inv, global_config_path().as_deref())
    }

    /// Rebuild a lifecycle consumer with the workspace key recorded when its
    /// stack was declared. Current config still supplies sync policy, but a
    /// namespace edit must not move the bytes under a declared stack.
    ///
    /// `destination` is the server the stack was declared on: a selected
    /// profile applies to it only when it names that server or none
    /// (`load_layers_for_stack`).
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
        // The remote DIRECTORY segment, which is not the compose
        // project name and must not become it: this one may be spelled
        // however ulak likes, and changing it would move every existing
        // workspace. `docker_project_name` owns the other question.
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

    /// Path of `p` inside the workspace. Every local path ulak names on
    /// the server goes through here, so "remote minus workspace == local
    /// minus anchor" holds by construction.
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

    /// The SSH destination for this project, ready for OpenSSH.
    pub fn ssh_dest(&self) -> Result<String> {
        Ok(self.destination()?.dest)
    }

    /// Where this command's Docker work goes, and what that displaced.
    ///
    /// The ONE place the pin and the config cascade meet. A caller that
    /// re-reads the cascade beside a pinned project has manufactured the
    /// second answer this whole class of bug is made of.
    pub fn destination(&self) -> Result<Destination> {
        let Some(pin) = &self.stack_pin else {
            return Ok(Destination {
                dest: ssh_dest(&self.config)?,
                drift: None,
            });
        };
        // Validated already, by `Desired::rebuild_for_stack`. Sending it
        // through `validate_ssh_dest` again would blame a TOML layer the
        // value never came from, and offer to edit it.
        Ok(Destination {
            dest: pin.destination.clone(),
            drift: drift_of(&self.config, &pin.destination)?,
        })
    }

    /// Remote workspace directory, relative to the remote home directory.
    /// Layout contract: ~/.ulak/workspaces/<namespace>/<workspace-id>/<project>/
    /// The workspace root holds the footprint laid out relative to its
    /// ANCHOR, so remote relative paths equal local relative paths.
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

    /// Same path, shown with ~/ for humans.
    pub fn remote_dir_shown(&self) -> String {
        format!("~/{}", self.remote_dir())
    }

    // The bootstrap directory used to be named here, as one fixed path
    // per workspace. It is built in `footprint::resolve` now, one per
    // INVOCATION, because a single shared one let two ulaks empty it
    // under each other — a path is not the sort of thing to hand out
    // from here once it stops being the same for everybody.

    /// The compose project this invocation addresses — docker's own
    /// cascade, settled by `adopt` and read from here by everything that
    /// needs it.
    pub fn compose_identity(&self) -> String {
        self.identity.clone()
    }

    /// The only project-name override model resolution may add.
    ///
    /// A foreground invocation contributes only an explicit user `-p`;
    /// otherwise Compose must read `.env`, top-level `name:` or its directory
    /// fallback itself. A rebuilt lifecycle consumer instead contributes the
    /// identity recorded when `up` declared the stack, because current name
    /// sources may now describe a different future stack.
    pub(crate) fn compose_model_project_name(&self) -> Option<&str> {
        self.stack_pin
            .as_ref()
            .map(|pin| pin.identity.as_str())
            .or(self.inv.project_name.as_deref())
    }

    /// Bind a rebuilt lifecycle consumer to the daemon and Docker project
    /// that the declaring command actually addressed. These are historical
    /// facts, not questions current config or a changed Compose `name:` may
    /// answer again.
    ///
    /// `config.host` is left exactly as the layers merged it. Writing the
    /// pin into it was the bug `destination()` exists for: the displaced
    /// answer was gone, so nothing could report that the two disagreed.
    pub(crate) fn pin_existing_stack(&mut self, destination: &str, identity: &str) {
        self.identity = identity.to_string();
        self.stack_pin = Some(StackPin {
            destination: destination.to_string(),
            identity: identity.to_string(),
        });
    }

    /// Take the two facts a resolved footprint settles: where this
    /// workspace is anchored, and which compose project it is.
    ///
    /// ONE function because it was two lines copied into three places
    /// and the third copy was missing its second: `doctor` refreshed the
    /// anchor and not the identity, so its pre-flight push wrote a
    /// manifest naming the LOCAL fallback while the `ulak sync` after it
    /// verified against the model's name — and the workspace refused
    /// itself with "the workspace directory on the server belongs to a
    /// DIFFERENT project". Measured on a real server by
    /// `e2e_doctor::a_file_doctor_pushed_can_still_be_retired`, on a
    /// fixture whose compose file names itself.
    ///
    /// The footprint is widened to the workspace's recorded anchor first,
    /// so the two agree on the widened one.
    pub fn adopt(&mut self, fp: &mut crate::footprint::Footprint) {
        fp.settle_anchor(self.workspace_id());
        self.anchor = fp.anchor.clone();
        self.identity = crate::compose::project_name(&self.inv, &fp.model_json);
    }

    /// Refresh the footprint of a stack whose Docker identity was
    /// already settled by a user command.
    ///
    /// The service can run long after `up`. If `ulak.toml`, an env file
    /// or top-level Compose `name:` changes meanwhile, recomputing the
    /// identity would make it abandon the stack that is still running
    /// and start reporting on a different one. `Desired` pins that
    /// identity; only the anchor is allowed to follow the current model.
    pub fn adopt_existing_stack(&mut self, fp: &mut crate::footprint::Footprint) {
        fp.settle_anchor(self.workspace_id());
        self.anchor = fp.anchor.clone();
    }

    /// `[sync]` read from the anchor this project is laid out under.
    /// `config.sync` stays as written — relative to the project
    /// directory — for anything that shows it or tells somebody what to
    /// write; everything that decides what travels asks here.
    pub fn sync_rules(&self) -> SyncCfg {
        crate::walk::rebase(&self.config.sync, &self.inv.project_dir, &self.anchor)
    }

    /// Remote path of this workspace's manifest — SIBLING of the project
    /// dir, so rsync --delete can never touch it.
    pub fn remote_manifest_path(&self) -> String {
        format!("{}/manifest.json", self.remote_workspace_root())
    }
}

/// A project bound to its server AND to its resolved footprint.
///
/// Every command that touches the server starts here, so the invocation,
/// the anchor and the footprint can never disagree — the anchor in
/// particular is only known once the footprint is resolved, and a stale
/// one would mean every remote path is at the wrong depth.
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

/// Bind a project whose invocation has already been selected.
///
/// `bind` is the door for an ordinary typed Compose invocation. Root
/// management commands come through here after `management` has recovered
/// and activated a declaration; other non-Compose routes may deliberately
/// leave the audit context untouched. Selection owns that choice, so this
/// lower layer resolves the server model without making it again.
pub(crate) fn bind_located(mut project: Project) -> Result<Bound> {
    let dest = project.ssh_dest()?;
    let ssh = crate::ssh::Ssh::new(&dest)?;
    let mut footprint = crate::footprint::resolve_cached(&project, &ssh, &dest)?;
    // The server's compose has now read the env files and the YAML, so
    // it can answer the three rungs argv never could.
    project.adopt(&mut footprint);
    Ok(Bound {
        project,
        ssh,
        dest,
        footprint,
    })
}

/// Where this project's ulak config lives: the nearest ancestor of
/// the project directory that carries one, else the project directory.
///
/// Root DISCOVERY is gone (it was the wrong question); this only
/// answers "whose rules apply", which a monorepo legitimately
/// answers one level up.
pub fn find_config_home(project_dir: &Path) -> PathBuf {
    workspace_home(project_dir).unwrap_or_else(|| project_dir.to_path_buf())
}

/// What the merged config answers beside a declared server, for a caller
/// that holds no `Project` — `ulak config` reports declarations without
/// selecting one. The single comparison; `Project::destination` uses it
/// too, so a report and a route can never grade the same pair differently.
///
/// `Unconfigured` is exactly "no host line": a host that IS there and
/// fails validation is an error, never a drift. Folding it into
/// `Unconfigured` let a pin hide a broken config — bare commands went on
/// addressing the declared server with no warning, while an unpinned
/// command in the same directory would have refused.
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

/// Config files at a location this Ulak never reads.
///
/// The global template Ulak writes once said the project layers lived under
/// `<project>/.config/`; they live at the root, beside the compose file. A
/// leftover under `.config/` is worse than absent: it still looks like the
/// file to edit, and an edit to it changes nothing. Measured on a real
/// checkout — the stale copy named a server that had been destroyed, the
/// live one named its replacement, and the user could not tell which file
/// Ulak had read.
pub fn misplaced_layers(config_home: &Path) -> Vec<PathBuf> {
    [PROJECT_CONFIG, LOCAL_CONFIG]
        .iter()
        .map(|name| config_home.join(".config").join(name))
        .filter(|path| path.is_file())
        .collect()
}

/// The nearest Ulak config is the local workspace boundary. This is a
/// read-only question: unlike `Workspace::locate`, it neither parses the
/// files nor mints an automatic namespace merely to identify the boundary.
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

/// `load_layers` with the environment and the typed flags as arguments.
///
/// `--host` and `ULAK_HOST` outrank a profile's host, and nothing else of
/// the profile: so moving a profile that names a server onto ANOTHER one
/// would lend that server's `sync` and `forward` settings to this one — a
/// scratch box's `max_delete = "unlimited"` governing a sync to
/// production. The rule `load_layers_for_stack` applies to a declared
/// stack's pin applies to the final host here: a typed `--server-profile`
/// is refused with both servers, and an exported `ULAK_PROFILE` is set
/// aside, since a standing answer in a shell must not stop the command
/// another layer aims elsewhere.
fn load_layers_with(
    config_home: &Path,
    global: Option<&Path>,
    env: &BTreeMap<String, String>,
    typed: Typed<'_>,
) -> Result<Config> {
    let resolved = resolve_layers_with(config_home, global, env, typed)?;
    // Ordinary commands still refuse a file they cannot parse; only
    // `ulak config` is allowed to report one and carry on, because a
    // diagnostic that dies on the thing it diagnoses is a dead end.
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

/// A typed `--server-profile` whose server `--host` or `ULAK_HOST` moved
/// to another one, in the words each was given as.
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

/// The layers again with no profile selected: the variable is the only
/// way one could still be selected, so it leaves the environment too.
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

/// `load_layers` for a stack already declared on `destination`.
///
/// The pin outranks every host, so a selected profile naming ANOTHER
/// server would only lend that server's `sync` and `forward` settings to
/// this one — a scratch box's `max_delete = "unlimited"` governing a sync
/// to production. Such a profile is set aside for this stack, as is an
/// exported `ULAK_PROFILE` this stack's layers do not define: one
/// variable in a shell must not stop `status`, the dashboard or the
/// service from loading the stacks of other checkouts. A TYPED name that
/// does not exist is still refused, and a typed profile naming another
/// server is refused by `management::adopt` with both servers.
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

/// The root flags typed for this command that are config layers: `--host`
/// and `--server-profile`, already validated. A struct so a test names
/// which one it passes.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Typed<'a> {
    pub host: Option<&'a str>,
    pub profile: Option<&'a str>,
}

/// The root `--server-profile`, once `main` has recorded it.
static PROFILE_FLAG: OnceLock<String> = OnceLock::new();

/// The spelling the profile flag is typed, refused and reported under.
/// Not `--profile`: that root flag is Docker Compose's own (`docker
/// compose --profile`), already re-emitted as a Compose global by every
/// rendered and spawned line, and a declaration's argv carries it too.
pub(crate) const PROFILE_FLAG_NAME: &str = "--server-profile";

/// The variable that selects a profile when no flag does.
pub(crate) const PROFILE_ENV: &str = "ULAK_PROFILE";

/// Record the `--server-profile` this process was given. Set once, by
/// `main`, before anything reads a layer; whether the name exists is a
/// question for the merged layers (`refuse_missing_profile`).
pub fn set_profile_flag(raw: &str) {
    // `main` calls this once per process; a second value cannot exist.
    let _ = PROFILE_FLAG.set(raw.to_string());
}

/// The `--server-profile` this command was given.
pub fn profile_flag() -> Option<&'static str> {
    PROFILE_FLAG.get().map(String::as_str)
}

/// A profile was asked for and no layer defines it.
///
/// Kept in `Resolved` rather than returned as an error so `ulak config` can
/// still report every layer and name the missing profile, the way it
/// reports a broken file; every other command refuses here.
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

/// The refusal for a profile no layer defines, naming the ones that exist.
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

/// The root `--host`, once `main` has validated and recorded it.
static HOST_FLAG: OnceLock<String> = OnceLock::new();

/// The spelling the flag is refused and reported under.
pub(crate) const HOST_FLAG_NAME: &str = "--host";

/// Record the `--host` this process was given, the top layer for `host`.
/// Set once, by `main`, before anything reads a layer; tests pass the
/// value to `resolve_layers_with` instead, so no test leaks it into
/// another.
pub fn set_host_flag(raw: &str) -> Result<()> {
    let host = validate_host_flag(raw)?;
    // `main` calls this once per process; a second value cannot exist.
    let _ = HOST_FLAG.set(host);
    Ok(())
}

/// The `--host` this command was given, already validated.
pub fn host_flag() -> Option<&'static str> {
    HOST_FLAG.get().map(String::as_str)
}

/// `--host` by the rule every configured host obeys (`ssh_dest_rule`), in
/// words that name the flag and the value as typed: the generic refusal
/// blames a config line and offers to remove it, which a flag does not have.
/// An empty value is refused, not read as unset: unlike `ULAK_HOST=${MAYBE}`,
/// nobody types `--host ""` meaning "the layer below".
pub(crate) fn validate_host_flag(raw: &str) -> Result<String> {
    validate_dest_flag(HOST_FLAG_NAME, raw)
}

/// Any flag whose value is one SSH destination (`--host`, and `ulak volume
/// copy`'s `--from`/`--to`), refused in words that name that flag.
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

/// A typed value as a refusal shows it: quoted when blank or when it
/// carries whitespace, so the reader can see what was actually passed.
fn shown_value(raw: &str) -> String {
    if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        format!("{raw:?}")
    } else {
        format!("`{raw}`")
    }
}

/// Where a setting's value came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Source {
    Default,
    File(PathBuf),
    Env(&'static str),
    /// A root flag typed for this command: `--host`.
    Flag(&'static str),
    /// The selected `[profiles.<name>]`, as written in `file`.
    Profile {
        name: String,
        file: PathBuf,
    },
}

/// The winning layer per key, recorded by the merge itself.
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
    /// Rendered rather than kept as an error so the report can print it
    /// and `load_layers` can still refuse with the same words.
    Broken(String),
}

#[derive(Debug)]
pub(crate) struct Layer {
    pub label: &'static str,
    pub path: PathBuf,
    /// The global slot was relocated by ULAK_CONFIG.
    pub pointed: bool,
    pub state: LayerState,
}

#[derive(Debug)]
pub(crate) struct Resolved {
    pub config: Config,
    pub layers: Vec<Layer>,
    pub won: Won,
    /// Files at the prototype location under `.config/`, which no layer
    /// above read. See `misplaced_layers`.
    pub ignored: Vec<PathBuf>,
    /// The profile this command asked for, found or not.
    pub profile: Option<Selected>,
}

/// A profile name asked for by `--server-profile` or `ULAK_PROFILE`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Selected {
    pub name: String,
    /// `Flag` or `Env`, for the refusal's words and `ulak config`.
    pub from: Source,
    /// Whether any layer defines it. A missing one applies nothing and is
    /// refused by every command but `ulak config` (`refuse_missing_profile`).
    pub found: bool,
}

/// Resolve the cascade against an explicit environment so tests never
/// touch the process-wide one, which they would race under `cargo test`.
/// The production twin above is the only place that reads `std::env`.
#[cfg(test)]
pub(crate) fn resolve_layers_in(
    config_home: &Path,
    global: Option<&Path>,
    env: &BTreeMap<String, String>,
) -> Result<Resolved> {
    resolve_layers_with(config_home, global, env, Typed::default())
}

/// `resolve_layers_in` with the typed root flags as an argument. The
/// selected profile applies over the files and under the environment;
/// `--host` applies last, over everything.
pub(crate) fn resolve_layers_with(
    config_home: &Path,
    global: Option<&Path>,
    env: &BTreeMap<String, String>,
    typed: Typed<'_>,
) -> Result<Resolved> {
    let mut config = Config::default();
    let mut won = Won::default();
    let mut layers: Vec<Layer> = Vec::new();

    // ULAK_CONFIG does not add a layer, it RELOCATES the global one —
    // the shape every comparable tool uses (KUBECONFIG, GH_CONFIG_DIR,
    // RCLONE_CONFIG name a file, they do not stack one on top). Keeping
    // it a layer of its own would also make it a project marker, and
    // pointing at /etc/ulak.toml would then move the anchor and re-lay
    // out the workspace on the server.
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
        // A discovered ulak.toml may be absent; a file named by
        // ULAK_CONFIG was ASKED for, so its absence is a mistake rather
        // than a default, and running on against the wrong server with no
        // sign the file never loaded is the failure worth refusing.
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

/// Apply the profile `--server-profile` or `ULAK_PROFILE` names, over the
/// merged files. `--server-profile > ULAK_PROFILE`, like `--host >
/// ULAK_HOST`. The profile is a named layer, not a route: each `ULAK_*`
/// variable and `--host` still outrank the one key they set.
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

/// One row per environment variable Ulak reads as configuration.
///
/// This table is the single inventory: `apply_env`, `ulak config` and the
/// docs all read it, and `every_setting_has_an_environment_variable`
/// proves no TOML key ships without one. The names are mechanical —
/// upper-case the key, dots to underscores, prefix `ULAK_` — but the
/// table is what is maintained, not a string-bending derivation, so the
/// answer can be looked up rather than recomputed.
///
/// `ULAK_TEST_*` is deliberately absent: those are test seams, not
/// product, and one prefix rule labels them without an enumerated list.
pub(crate) struct EnvVar {
    pub name: &'static str,
    /// The TOML key it overrides; `None` for an env-only surface.
    pub key: Option<&'static str>,
    /// Its value never reaches any output: `ulak config` shows only that
    /// it is set, in both the human and the JSON form.
    pub secret: bool,
}

/// The prefix every test seam lives under. Product configuration never
/// uses it, so one rule labels the hooks instead of an enumerated list.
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

/// The workspace identity this run declares, if any.
///
/// A workspace on the server carries a random UUID, and a machine that
/// has lost its own copy cannot tell "mine, before the state directory
/// was wiped" from "another machine using the same checkout path". Only a
/// human knows, so Ulak asks — and a run with no terminal refuses rather
/// than guessing, which is right for a laptop and fatal for CI: the state
/// directory is fresh every job, so the FIRST run creates the workspace
/// and the second is refused.
///
/// This is that human answering in advance, in writing, in the pipeline
/// definition. The alternative — persisting XDG_STATE_HOME across jobs —
/// keeps working and buys back deletion reconciliation as well.
pub fn declared_workspace_uuid() -> Result<Option<String>> {
    declared_workspace_uuid_in(&std::env::vars().collect())
}

fn declared_workspace_uuid_in(env: &BTreeMap<String, String>) -> Result<Option<String>> {
    let Some(raw) = env_value(env, "ULAK_WORKSPACE_UUID") else {
        return Ok(None);
    };
    // It is written into the manifest and compared byte for byte, so a
    // stray newline from a `$(...)` would make every later run see a
    // different identity than the one meant.
    if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(
            fail!("ULAK_WORKSPACE_UUID is not a workspace identity: `{raw}`")
                .now("use one word with no spaces, such as the uuid ulak minted for this workspace")
                .into_err(),
        );
    }
    Ok(Some(raw.to_string()))
}

/// The variable that overrides one TOML key, for errors that must name
/// the way out of a read-only checkout.
pub(crate) fn env_var_for(key: &str) -> Option<&'static str> {
    ENV_VARS.iter().find(|v| v.key == Some(key)).map(|v| v.name)
}

/// The file the global layer is read from: `ULAK_CONFIG` when it names
/// one, otherwise the default slot. `resolve_layers_in` makes the same
/// choice through here, and so does a reader that only watches the
/// layers for an edit (`service::config_stamps`).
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

/// An empty variable is an UNSET one, not an empty value. CI writes
/// `ULAK_HOST=${MAYBE}` all the time, and the predictable answer to a
/// blank is "the layer below still wins", not "the host is the empty
/// string". Matches how `XDG_*` is already read in this codebase.
fn env_value<'a>(env: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    env.get(name).map(String::as_str).filter(|v| !v.is_empty())
}

/// The topmost file-free layer: every individual variable, applied over
/// whatever the files agreed on.
///
/// Walked against `ENV_VARS` rather than a second hand-written list, so
/// the inventory is the thing maintained and cannot drift from what is
/// actually read.
fn apply_env(config: &mut Config, env: &BTreeMap<String, String>, won: &mut Won) -> Result<()> {
    for var in ENV_VARS {
        let Some(raw) = env_value(env, var.name) else {
            continue;
        };
        if let Some(key) = var.key {
            won.set_env(key, var.name);
        }
        match var.name {
            // Read before the layers, in `load_layers_in`: it decides
            // WHICH file the global layer is, so it cannot be applied
            // after that layer has already been merged.
            "ULAK_CONFIG" => {}
            // Env-only of necessity: the switch that decides whether the
            // global config gets WRITTEN cannot live inside the file it
            // would create. `global_config_auto` reads it leniently
            // before any command runs; the refusal has to happen here or a
            // typo would silently keep meaning "yes, create it".
            "ULAK_GLOBAL_CONFIG_AUTO" => {
                env_bool(var.name, raw)?;
            }
            // Read before the variables, in `select_profile`: a profile is
            // a layer UNDER them, so it cannot be applied in this pass.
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
            // No warning, unlike a project TOML carrying [service]:
            // whoever sets an environment variable is the machine's owner
            // or the CI job's, not a checked-in file speaking for someone
            // else's machine.
            "ULAK_SERVICE_AUTO" => config.service.auto = env_bool(var.name, raw)?,
            // Unreachable while `every_row_in_the_table_reaches_a_field`
            // passes: a row with no arm here would be inventory that does
            // nothing, which is exactly what that test refuses.
            _ => {}
        }
    }
    Ok(())
}

/// Newline-separated, because a gitignore pattern may legitimately
/// contain a comma, a space or a colon — every separator the other tools
/// chose. Newline is the one byte it cannot contain, since that is
/// gitignore's own separator. No `\n` escape is accepted either: a
/// backslash is meaningful in gitignore syntax, so `\n` could honestly
/// mean a literal `n`.
fn env_list(raw: &str) -> Vec<String> {
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

/// Only `true` and `false`, the spellings TOML already accepts. Adding
/// git's richer vocabulary (`yes`, `on`, `1`) here would mean two
/// answers to "what is a boolean in Ulak", one per surface.
fn env_bool(name: &str, raw: &str) -> Result<bool> {
    match raw {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(fail!("{name} is not a boolean: `{other}`")
            .now(format!("set {name} to true or false"))
            .into_err()),
    }
}

/// `REMOTE:LOCAL` entries, one per line — the list rule `env_list`
/// follows, so every multi-valued variable splits the same way.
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

/// `ULAK_FORWARD_EXTRA` / `ULAK_FORWARD_REVERSE` refused in the list
/// rule's words: one entry per line, as `env_list` splits every list.
fn env_ports_refusal(name: &str, why: String, example: &str) -> anyhow::Error {
    fail!("{name} is not a port list: {why}")
        .now(format!(
            "set {name} to one entry per line, for example {name}=$'{example}'"
        ))
        .into_err()
}

/// The `--max-delete` value, refused in Ulak's own words.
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
        // A run with no writable checkout — CI, an agent's container —
        // cannot take the advice above, and the variable that replaces it
        // is the whole reason the environment layer exists.
        if let Some(var) = env_var_for("host") {
            err = err.now(format!("or set it for this run: {var}=<ssh-host>"));
        }
        return Err(err
            .now("or create a project config: ulak init <ssh-host>")
            .into_err());
    };
    validate_ssh_dest(raw_host)
}

/// Validate one destination before it can reach either OpenSSH or rsync.
/// Kept at the config boundary so `init` and loaded config accept exactly
/// the same spellings.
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

/// Why a host is no SSH destination; the words are each caller's own.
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

/// The settings that belong to this MACHINE, read from the global
/// layer alone.
///
/// The service is one per machine, not one per project, so no project's
/// committed config gets a say in whether it runs. Read before any
/// project exists, because the answer decides whether the service starts
/// looking for one.
pub fn machine_config() -> Config {
    machine_config_in(&std::env::vars().collect())
}

fn machine_config_in(env: &BTreeMap<String, String>) -> Config {
    let mut config = Config::default();
    let mut won = Won::default();
    // ULAK_CONFIG relocates this layer here too, or the service would
    // read a different global config than every command does.
    let global = match env_value(env, "ULAK_CONFIG") {
        Some(raw) => Some(PathBuf::from(raw)),
        None => global_config_path(),
    };
    if let Some(path) = global
        && let Ok(Some(layer)) = read_layer(&path)
    {
        config.apply(layer, true, &path, &mut won);
    }
    // A bad value cannot refuse anything here — nobody typed a command —
    // so the machine keeps the default it already had. The same variable
    // is refused loudly on the next command anyone runs.
    let _ = apply_env(&mut config, env, &mut won);
    config
}

/// May the first run in a terminal write the global config?
///
/// Lenient for `machine_config_in`'s reason and no other: this is decided
/// before anyone's command runs, so a value that is not a boolean keeps
/// the default instead of refusing a command nobody has typed yet. The
/// same variable is refused out loud by `apply_env` on that same run.
///
/// `ULAK_CONFIG` answers no as well. It RELOCATES the global layer, so
/// the default path is not the file this run reads, and seeding a layer
/// that will never load is worse than leaving the home directory alone.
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

/// Compose-safe project name: lowercase, [a-z0-9_-], must not be empty.
/// Compose's OWN normalization of a derived project name, measured
/// against Compose v5.3.1 rather than remembered:
///
/// | directory        | `docker compose config` says |
/// |------------------|------------------------------|
/// | `UPPER`          | `upper`                      |
/// | `Weird_Dir.Name` | `weird_dirname`              |
/// | `my project`     | `myproject`                  |
/// | `a@b#c`          | `abc`                        |
/// | `ÜST.dizin`      | `stdizin`                    |
/// | `-leading`       | `leading`                    |
/// | `_under`         | `under`                      |
/// | `...`            | refuses: "must not be empty" |
///
/// So: lowercase, DELETE everything outside `[a-z0-9_-]`, then drop
/// leading characters that are not a letter or a digit.
///
/// Deliberately not `sanitize_name` below, and the difference is the
/// point: that one substitutes a `-` for each bad character and answers
/// `project` for a name with none left, which is right for the REMOTE
/// DIRECTORY it names — a directory may be spelled however we like, and
/// changing it would move every existing workspace. This one has to
/// agree with docker character for character, because the string it
/// produces is compared against what the server's own compose computed.
pub fn docker_project_name(raw: &str) -> String {
    raw.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '-')
        .skip_while(|c| !c.is_ascii_alphanumeric())
        .collect()
}

/// Ulak's own normalization for the remote workspace DIRECTORY. See
/// `docker_project_name` for why the two are not one function.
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

    /// A project rooted at `dir`, captured the way a bare `ulak sync`
    /// in that directory would capture it.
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

    /// A project at `dir` whose own layer names `host`, or names nothing.
    fn hosted_at(dir: &Path, host: Option<&str>) -> Project {
        if let Some(host) = host {
            write(&dir.join(PROJECT_CONFIG), &format!("host = \"{host}\"\n"));
        }
        write(&dir.join("compose.yaml"), "services: {}\n");
        load_at(dir, None).expect("a project with a compose file")
    }

    /// The bug both accessors exist for, reproduced on a real machine: a
    /// user destroyed their server and pointed the checkout at a new one;
    /// `ulak config` then printed the new host while `ulak doctor` in the
    /// same directory timed out against the old one, with nothing saying
    /// the two disagreed. The pin still WINS — a config edit must not move
    /// a running stack — but it no longer erases what it displaced.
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

    /// The accepting, ordinary case: pin and config agree and nothing is
    /// reported. A drift that fired on every declared stack would be noise
    /// on every root command.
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

    /// A config that stopped naming any host is not a disagreement: nothing
    /// else claims to know where the stack lives, so the pin answers alone
    /// and the drift says so rather than inventing a second server.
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

    /// A host that is configured but could never reach OpenSSH is a broken
    /// config, and a pin must not paper over it: the same directory's
    /// unpinned commands refuse, so the pinned ones refuse with the same
    /// words rather than quietly addressing the declared server.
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

    /// An ordinary command has no pin: `destination` is exactly the config
    /// cascade, and nothing was displaced.
    #[test]
    fn an_unpinned_project_answers_the_configured_host_with_no_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let project = hosted_at(&dir, Some("only-server"));

        let destination = project.destination().unwrap();
        assert_eq!(destination.dest, "only-server");
        assert_eq!(destination.drift, None);
    }

    /// A leftover at the prototype location is named, and only when it is
    /// there: the ordinary checkout must not be told about a directory it
    /// does not have. Both spellings count, because both were written.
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

    /// The regression this guards: a new TOML key shipping with no way to
    /// set it from the environment, which a CI job or an agent cannot fix
    /// because it has no writable checkout. The schema is read out of this
    /// very file, so adding a field to a `Raw*` struct without a row in
    /// `ENV_VARS` fails here rather than being discovered in a pipeline.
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
                    // A profile's keys are the settings above again, each
                    // outranked by its own variable; `ULAK_PROFILE` selects.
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
            // The nested tables appear as fields of RawLayer too; their
            // own struct contributes the leaf names.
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
            // `service.notify` is parsed and deliberately never read, so
            // an environment variable for it would promise something the
            // product does not do.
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

    /// A row nobody reads is inventory that lies: `ulak config` would
    /// advertise a variable that changes nothing.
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

    /// `--host` is typed for one command, so it outranks every standing
    /// answer: the environment and each file, whichever of them is set.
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

    /// Profiles merge field by field across the three files, and only a
    /// selected one applies: over every file, under each `ULAK_*` variable
    /// and `--host`, and with `--server-profile > ULAK_PROFILE`.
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

        // Defined in any layer, merged field by field; none selected, none applied.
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
        // Settings the profile does not carry keep the files' answer.
        assert_eq!(gpu.won.of("sync.include"), Source::Default);

        // `--server-profile` > `ULAK_PROFILE`; the variable alone selects too.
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

        // Each variable and `--host` outrank the one key they set.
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

    /// `--host` and `ULAK_HOST` win a profile's host, but its sync and
    /// forward settings belong to the server it names: moved onto another
    /// server, a typed profile is refused with both servers as typed, and
    /// an exported one is set aside whole, as for a declared stack.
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

        // Not moved: the profile applies, and so it does when `--host` or
        // the variable names its own server again.
        for (vars, host) in [
            (&[][..], None),
            (&[][..], Some("scratch")),
            (&[("ULAK_HOST", " scratch ")][..], None),
        ] {
            let got = load(vars, host, Some("scratch")).unwrap();
            assert_eq!(got.sync.max_delete, DeleteBudget::Unlimited, "{vars:?}");
            assert!(!got.forward.auto, "{vars:?}");
        }

        // Typed and moved: refused, in the words the mover was given in.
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

        // Exported and moved: set aside whole, the mover's host kept.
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

        // A profile naming no server moves nowhere, typed or exported.
        let got = load(&[("ULAK_HOST", "prod")], None, Some("quiet")).unwrap();
        assert!(!got.forward.auto);
        let got = load(&[(PROFILE_ENV, "quiet")], Some("prod"), None).unwrap();
        assert!(!got.forward.auto);
        assert_eq!(got.host.as_deref(), Some("prod"));
    }

    /// A profile no layer defines is refused by every command with the
    /// names that do exist, in the words of whatever asked for it; `ulak
    /// config` gets the same answer as data instead of an error.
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

    /// A declared stack keeps its server, so a selected profile lends its
    /// settings only when it names that server or none: one naming another
    /// server is set aside, and so is an exported name this stack's layers
    /// do not define, so one variable cannot stop other checkouts' stacks
    /// from loading. A typed name that exists nowhere is still refused.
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

    /// A profile carries a server's settings and nothing else: an unknown
    /// key, a checkout's or a machine's setting, or a name a shell would
    /// need quoted is refused while the file is read.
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

    /// The flag obeys the rule every configured host does, and its refusal
    /// names the flag and the value as typed rather than a config line.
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

    /// A gitignore pattern may legitimately hold a comma, a space or a
    /// colon — the separators every comparable tool picked. Newline is
    /// the one byte it cannot hold.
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

    /// Lists REPLACE, on every layer. The environment does not get a
    /// merging rule of its own — that would be a second answer to "how do
    /// two layers combine", which is how `.env` silently stops travelling.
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

    /// Machine-wide by nature: a checked-in `[service]` is ignored with a
    /// warning because a project cannot speak for someone else's machine,
    /// but whoever exports a variable IS that machine's owner.
    #[test]
    fn the_service_switch_is_read_from_the_environment_without_a_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let got =
            load_layers_in(tmp.path(), None, &env(&[("ULAK_SERVICE_AUTO", "false")])).unwrap();
        assert!(!got.service.auto);
    }

    /// Every other switch test spells the value `false` or a word that is
    /// not a boolean, so nothing proved `true` was read as ON: a slip that
    /// answered `false` to both spellings would leave
    /// `ULAK_FORWARD_AUTO=true` looking obeyed while no port ever came
    /// back, and it is the ON direction a config file has already turned
    /// off that a CI job actually needs.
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

    /// ULAK_CONFIG RELOCATES the global layer rather than stacking on
    /// top of the files: the project's own config still wins, exactly as
    /// it does over `~/.config/ulak/config.toml`.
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

    /// The file-with-no-shared-history rule is a decision, so it reads from
    /// the file and the environment, defaults to sending — a wiped CI runner
    /// has no human to resolve a hold — and refuses a value that is neither.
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

    /// A discovered `ulak.toml` may be absent; this one was asked for by
    /// name. Silently ignoring the typo would run against the wrong
    /// server with no sign that the file never loaded.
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

    /// A read-only checkout cannot take "edit ulak.toml" for an answer.
    #[test]
    fn the_missing_host_refusal_names_the_variable_too() {
        let err = ui::flatten(&ssh_dest(&Config::default()).unwrap_err());
        assert!(err.contains("ULAK_HOST"), "{err}");
    }

    /// The guard may be lifted, but only by NAME. `999999999` reached the
    /// same place while reading like a typo, and nothing downstream could
    /// tell a lifted guard from a fat-fingered one.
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

        // And it says so wherever it is shown.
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

    /// A word that is not `unlimited` must not be read as some number.
    /// In TOML it fails while the file is read, so it becomes the same
    /// "is not valid Ulak TOML" refusal as every other type error.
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

    /// `max_delete = -1` reads like "no limit" and is the shape a shell
    /// habit produces. It arrives on the signed arm, where the conversion
    /// it fails is the only thing between it and a budget of eighteen
    /// quintillion deletions, so it must be refused while the file is
    /// read — as the same "is not valid Ulak TOML" every type error gets.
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

    /// The refusal it removes is the one that stops a wiped runner on its
    /// SECOND job: the first created the workspace, and the second has no
    /// local claim to compare against the uuid the server now holds.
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

    /// It is written into the manifest and compared byte for byte, so a
    /// newline picked up from `$(cat id)` would make every later run see
    /// a different identity than the one that was meant.
    #[test]
    fn a_workspace_identity_with_whitespace_is_refused() {
        for bad in ["9f2c fixed", "9f2c\n", "\t9f2c"] {
            let err = declared_workspace_uuid_in(&env(&[("ULAK_WORKSPACE_UUID", bad)]))
                .unwrap_err()
                .to_string();
            assert!(err.contains("ULAK_WORKSPACE_UUID"), "{err}");
        }
    }

    /// The name is not free-form. Every variable is the key upper-cased
    /// with dots turned into underscores, so a setting added later has
    /// one obvious spelling and nobody has to invent — or look up — a
    /// second one.
    #[test]
    fn each_variable_is_named_by_the_mechanical_rule() {
        for var in ENV_VARS {
            let Some(key) = var.key else { continue };
            let expected = format!("ULAK_{}", key.to_uppercase().replace('.', "_"));
            assert_eq!(var.name, expected, "{key} broke the naming rule");
        }
    }

    /// The service decides whether to run at all from this, and it starts
    /// with no project in sight — so it reads the environment the same
    /// way every command does, or `ULAK_SERVICE_AUTO=false` would be
    /// obeyed by the CLI and ignored by the thing it is about.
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

    /// Nobody typed a command here, so there is no one to refuse to: the
    /// machine keeps the default it had, and the same bad value is
    /// refused loudly by the next command anyone runs.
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
        // project layer value survives where local layer is silent
        assert_eq!(p.config.sync.exclude, vec!["node_modules"]);
        // local layer overrides project layer
        assert_eq!(p.config.sync.max_delete, DeleteBudget::Limit(99));
        assert_eq!(p.workspace_namespace(), "my-laptop");
        // defaults survive everywhere else
        assert_eq!(p.config.sync.include, vec![".env"]);
        assert!(p.config.forward.auto);
    }

    /// `ulak config` answers "why is it this value?" from what the merge
    /// recorded, so a branch that sets a field without recording its layer
    /// reports `default` beside a file that plainly sets it — and the
    /// reader goes looking for the setting in the wrong place. Two
    /// branches were never proved to record anything.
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

    /// A remap is read as a whole table per layer: the checkout's file
    /// replaces the project's map rather than adding to it, and the
    /// layer that set it is the one `ulak config` names.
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

    /// Every way a remap can name something that is not a bindable port,
    /// or aim two server ports at one local port, refuses the file with
    /// the reason — and the accepting cases beside them still load.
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

        // The accepting edges: the highest port, and a port mapped to
        // itself, which changes nothing and is not worth refusing.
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

    /// Both lists take a bare port or `BIND:TARGET`, as a string or a
    /// TOML integer, sorted on the way in; a later layer replaces each
    /// whole list, an empty one clears it, and the layer is named.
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

    /// Every entry that is not a bindable port, names an address, or
    /// binds one port twice refuses the file with the reason; the
    /// accepting edges beside them still load.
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

        // The accepting edges: the highest port, one server port per
        // local port in reverse (two may share a local target), and two
        // local ports reaching one server port through extra.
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

    /// A remote filesystem is separate without appearing in its locator,
    /// but its local receipts still need a different key. Otherwise a
    /// deletion confirmed by server A retires server B's ownership row.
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

    /// A foreground command must leave `.env` and top-level `name:` to
    /// Compose, while a service rebuild must keep addressing the stack that
    /// was declared before either source changed. This accessor is shared by
    /// the bootstrap command and its cache signature so they cannot diverge.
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
        // A monorepo: rules at the top, compose file deep inside. The
        // compose file's own directory stays the project directory.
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

    /// A model that reaches less than the workspace already holds — a
    /// profile that stays inside the project, after one that mounted a
    /// sibling — is laid out under the recorded, wider anchor through
    /// both doors, or `ensure_workspace` refuses it on every rerun. And
    /// `[sync]` keeps meaning the project directory under that anchor.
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

    /// `ULAK_CONFIG` relocates the global layer for every reader, the one
    /// that only watches the files included; an empty one relocates
    /// nothing.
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
        // Measured before this existed: writing exactly the line the
        // docs recommended made `deny_unknown_fields` reject the file
        // and status/doctor/sync/clean all exited 1. The off switch for
        // a background service cannot be the thing that breaks the CLI.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        write(&root.join("compose.yaml"), "services: {}\n");

        // Default: on.
        assert!(load_at(&root, None).unwrap().config.service.auto);

        // Global layer decides.
        let global = tmp.path().join("global.toml");
        write(&global, "[service]\nauto = false\nnotify = false\n");
        let p = load_at(&root, Some(&global)).unwrap();
        assert!(!p.config.service.auto);
        assert!(!p.config.service.notify);

        // A cloned repo's committed config cannot turn a machine-wide
        // service on (or off) behind the user's back — but it PARSES,
        // which is the whole point.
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
        // …and the compose-project one does NOT, which is the whole
        // reason there are two. Every row measured against Compose
        // v5.3.1 by putting a stack in a directory of that name and
        // reading `docker compose config --format json | .name`.
        for (dir, docker_says) in [
            ("UPPER", "upper"),
            ("Weird_Dir.Name", "weird_dirname"),
            ("my project", "myproject"),
            ("a@b#c", "abc"),
            ("ÜST.dizin", "stdizin"),
            ("-leading", "leading"),
            ("_under", "under"),
            ("123start", "123start"),
            // Docker refuses this one outright ("project name must not
            // be empty"), and letting it refuse in its own words is the
            // faithful thing to do with a name nothing survives.
            ("...", ""),
        ] {
            assert_eq!(docker_project_name(dir), docker_says, "directory {dir:?}");
        }
        // Every non-ASCII character collapses to '-', then the edges are
        // trimmed — the branch a plain-ASCII input never reaches.
        assert_eq!(sanitize_name("Ünïcøde Prøject"), "n-c-de-pr-ject");
        assert_eq!(sanitize_name("..."), "project");
    }

    /// Both answers, not only the refusal: `env_bool` once shipped with
    /// tests for `false` and for garbage, so its `true` arm never ran.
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

    /// `ULAK_CONFIG` relocates the global layer, so the default path is
    /// not the file this run reads. Seeding it would leave a template
    /// nothing loads in a home directory nobody asked ulak to touch.
    #[test]
    fn a_relocated_global_layer_is_never_seeded() {
        assert!(!global_config_auto_in(&env(&[(
            "ULAK_CONFIG",
            "/somewhere/else.toml"
        )])));
    }

    /// The lenient read cannot refuse anything, so the loud refusal has to
    /// come from the ordinary environment pass — otherwise
    /// `ULAK_GLOBAL_CONFIG_AUTO=no` would quietly go on meaning "yes".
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
