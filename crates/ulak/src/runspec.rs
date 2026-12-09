use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::net::TcpListener;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};

use crate::catalog::Resolved;
use crate::config::{Project, Workspace};
use crate::docker::{Remote, remote_workdir, status_code, tty_for};
use crate::footprint::{Entry, Footprint, Why};
use crate::invocation::common_ancestor;
use crate::lockfile::WorkspaceLock;
use crate::ssh::{Ssh, sh_quote};
use crate::sync;
use crate::ui::{self, fail};

// Probed against the client binary, not only `--help`: hidden flags such as `--net` and
// `--kernel-memory` take values.
const LONG_WITH_VALUE: &[&str] = &[
    "add-host",
    "annotation",
    "attach",
    "blkio-weight",
    "blkio-weight-device",
    "cap-add",
    "cap-drop",
    "cgroup-parent",
    "cgroupns",
    "cidfile",
    "cpu-count",
    "cpu-percent",
    "cpu-period",
    "cpu-quota",
    "cpu-rt-period",
    "cpu-rt-runtime",
    "cpu-shares",
    "cpus",
    "cpuset-cpus",
    "cpuset-mems",
    "detach-keys",
    "device",
    "device-cgroup-rule",
    "device-read-bps",
    "device-read-iops",
    "device-write-bps",
    "device-write-iops",
    "dns",
    "dns-opt",
    "dns-option",
    "dns-search",
    "domainname",
    "entrypoint",
    "env",
    "env-file",
    "expose",
    "gpus",
    "group-add",
    "health-cmd",
    "health-interval",
    "health-retries",
    "health-start-interval",
    "health-start-period",
    "health-timeout",
    "hostname",
    "io-maxbandwidth",
    "io-maxiops",
    "ip",
    "ip6",
    "ipc",
    "isolation",
    "kernel-memory",
    "label",
    "label-file",
    "link",
    "link-local-ip",
    "log-driver",
    "log-opt",
    "mac-address",
    "memory",
    "memory-reservation",
    "memory-swap",
    "memory-swappiness",
    "mount",
    "name",
    "net",
    "net-alias",
    "network",
    "network-alias",
    "oom-score-adj",
    "pid",
    "pids-limit",
    "platform",
    "publish",
    "pull",
    "restart",
    "runtime",
    "security-opt",
    "shm-size",
    "stop-signal",
    "stop-timeout",
    "storage-opt",
    "sysctl",
    "tmpfs",
    "ulimit",
    "user",
    "userns",
    "uts",
    "volume",
    "volume-driver",
    "volumes-from",
    "workdir",
];

const LONG_WITHOUT_VALUE: &[&str] = &[
    "detach",
    "disable-content-trust",
    "help",
    "init",
    "interactive",
    "no-healthcheck",
    "oom-kill-disable",
    "privileged",
    "publish-all",
    "quiet",
    "read-only",
    "rm",
    "sig-proxy",
    "tty",
    "use-api-socket",
];

// `-h` is `--hostname`; a value-taking letter swallows the rest of its bundle.
const SHORT_WITH_VALUE: &str = "acehlmpuvw";
const SHORT_WITHOUT_VALUE: &str = "diPqt";

pub fn run(resolved: &Resolved) -> Result<ExitCode> {
    let mut args = resolved.argv.clone();
    let workspace = Workspace::locate()?;
    let remote = Remote::to(&workspace.ssh_dest()?)?;
    let ssh = remote.ssh.clone();
    let command = resolved.entry.name();
    let runs_container = resolved.entry.path.last() == Some(&"run");
    let forward_auto = workspace.config.forward.auto;
    let remap = workspace.config.forward.remap.clone();

    let spec = RunSpec::parse(&workspace.root, &workspace.cwd, &args, resolved.tail_start)?;
    for source in &spec.server_refs {
        ui::warn(&format!(
            "{source} is resolved on the server, not here — ulak carries only what is inside {}",
            workspace.root.display()
        ));
    }

    if spec.is_empty() {
        let launch = Launch {
            remote: &remote,
            resolved,
            spec: &spec,
            runs_container,
            forward_auto,
            remap: &remap,
        };
        return status_code(launch.docker(&args, None)?);
    }

    let anchor =
        crate::invocation::workspace_anchor(workspace.workspace_id(), workspace.root.clone());
    let footprint = spec.footprint(&anchor, &format!("docker {command}"));
    spec.rewrite(&workspace.cwd, &mut args);
    let project = workspace.into_project(anchor);
    let workdir = remote_workdir(&project)?;

    let needs_sync = footprint.entries.iter().any(|e| e.exists);
    // `--cidfile` touches the remote tree even with nothing to sync, so it still needs the
    // lock and `ensure_workspace`.
    let touches_workspace = needs_sync || spec.cidfile.is_some();
    let mut lock = None;
    if touches_workspace {
        let guard = WorkspaceLock::acquire(project.workspace_id())?;
        if needs_sync {
            let report = sync::run_sync(
                &project,
                &footprint,
                &ssh,
                &sync::SyncOptions {
                    dry_run: false,
                    max_delete_override: None,
                    quiet: true,
                    over_budget: sync::OverBudget::Ask,
                },
                &crate::proc::Budget::new(crate::proc::RECONCILE),
            )?;
            if report.pushed + report.deleted > 0 {
                ui::dim(&format!(
                    "workspace synced ({} pushed, {} deleted)",
                    report.pushed, report.deleted
                ));
            }
        } else {
            crate::workspace::claim_workspace(&ssh, &project)?;
        }
        lock = Some(guard);
    }

    if let Some(cid) = &spec.cidfile {
        clear_remote_cidfile(&project, &ssh, &cid.local)?;
    }

    // A foreground run releases the lock: it may hold the terminal for hours.
    if runs_container && !spec.detach {
        lock = None;
    }

    let launch = Launch {
        remote: &remote,
        resolved,
        spec: &spec,
        runs_container,
        forward_auto,
        remap: &remap,
    };
    let status = launch.docker(&args, Some(&workdir))?;

    // A pull failure must never replace docker's exit code.
    if runs_container
        && needs_sync
        && let Err(e) = pull_home(&project, &footprint, &ssh, lock.take())
    {
        ui::render_error(&e);
    }
    if runs_container {
        missing_sources_stayed_there(&footprint, &project.inv.cwd);
    }
    // Docker writes the cidfile on create, so it is fetched whatever the exit code.
    if let Some(cid) = &spec.cidfile
        && let Err(e) = fetch_cidfile(&project, &ssh, &cid.local)
    {
        ui::render_error(&e);
    }

    status_code(status)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Separate(usize),
    Inline { index: usize, offset: usize },
}

impl Slot {
    fn get(self, args: &[String]) -> &str {
        match self {
            Slot::Separate(i) => &args[i],
            Slot::Inline { index, offset } => &args[index][offset..],
        }
    }

    fn set(self, args: &mut [String], value: &str) {
        match self {
            Slot::Separate(i) => args[i] = value.to_string(),
            Slot::Inline { index, offset } => {
                args[index] = format!("{}{value}", &args[index][..offset]);
            }
        }
    }
}

#[derive(Debug)]
struct Input {
    slot: Slot,
    prefix: String,
    suffix: String,
    csv_quoted: bool,
    local: PathBuf,
    why: Why,
    writable: bool,
}

#[derive(Debug)]
struct CidFile {
    slot: Slot,
    local: PathBuf,
}

#[derive(Debug, Default)]
struct RunSpec {
    inputs: Vec<Input>,
    cidfile: Option<CidFile>,
    server_refs: Vec<String>,
    detach: bool,
    interactive: bool,
    publishes: Vec<(&'static str, String)>,
    publish_all: bool,
}

enum Source {
    Local(PathBuf),
    // Only a leading `~/` passes `sh_quote` unquoted and expands against the remote home.
    Server,
    Daemon,
}

impl RunSpec {
    fn parse(root: &Path, cwd: &Path, args: &[String], tail_start: usize) -> Result<RunSpec> {
        let mut spec = RunSpec::default();
        let mut i = tail_start;
        while i < args.len() {
            let arg = args[i].as_str();
            if arg == "--" {
                break;
            }
            if let Some(long) = arg.strip_prefix("--") {
                if long == "help" {
                    return Ok(RunSpec::default());
                }
                if let Some((name, _)) = long.split_once('=') {
                    // An inline value cannot swallow the next word, so unknown flags are harmless.
                    let offset = "--".len() + name.len() + "=".len();
                    spec.claim(name, Slot::Inline { index: i, offset }, root, cwd, args)?;
                    i += 1;
                    continue;
                }
                if LONG_WITHOUT_VALUE.contains(&long) {
                    spec.detach |= long == "detach";
                    spec.interactive |= long == "interactive";
                    spec.publish_all |= long == "publish-all";
                    i += 1;
                    continue;
                }
                if !LONG_WITH_VALUE.contains(&long) {
                    return Err(unknown_flag(arg));
                }
                if i + 1 == args.len() {
                    break;
                }
                spec.claim(long, Slot::Separate(i + 1), root, cwd, args)?;
                i += 2;
                continue;
            }
            if arg.len() > 1
                && let Some(bundle) = arg.strip_prefix('-')
            {
                i += spec.claim_bundle(arg, bundle, i, root, cwd, args)?;
                continue;
            }
            // Past the image, paths are inside the container.
            break;
        }
        Ok(spec)
    }

    fn claim_bundle(
        &mut self,
        arg: &str,
        bundle: &str,
        index: usize,
        root: &Path,
        cwd: &Path,
        args: &[String],
    ) -> Result<usize> {
        for (pos, c) in bundle.char_indices() {
            if SHORT_WITH_VALUE.contains(c) {
                let rest = &bundle[pos + c.len_utf8()..];
                let (slot, consumed) = if rest.is_empty() {
                    if index + 1 == args.len() {
                        return Ok(1);
                    }
                    (Slot::Separate(index + 1), 2)
                } else {
                    // Docker drops one `=` between a bundled flag and its attached value.
                    let eaten = usize::from(rest.starts_with('='));
                    let offset = "-".len() + pos + c.len_utf8() + eaten;
                    (Slot::Inline { index, offset }, 1)
                };
                match c {
                    'v' => self.claim("volume", slot, root, cwd, args)?,
                    'a' => self.claim("attach", slot, root, cwd, args)?,
                    'p' => self.claim("p", slot, root, cwd, args)?,
                    _ => {}
                }
                return Ok(consumed);
            }
            if !SHORT_WITHOUT_VALUE.contains(c) {
                return Err(unknown_flag(arg));
            }
            // pflag reads `=` after a shorthand as its value, even for bools, ending the cluster.
            let rest = &bundle[pos + c.len_utf8()..];
            if let Some(value) = rest.strip_prefix('=') {
                self.detach |= c == 'd' && flag_bool(value);
                self.interactive |= c == 'i' && flag_bool(value);
                self.publish_all |= c == 'P' && flag_bool(value);
                return Ok(1);
            }
            self.detach |= c == 'd';
            self.interactive |= c == 'i';
            self.publish_all |= c == 'P';
        }
        Ok(1)
    }

    fn claim(
        &mut self,
        flag: &str,
        slot: Slot,
        root: &Path,
        cwd: &Path,
        args: &[String],
    ) -> Result<()> {
        let value = slot.get(args);
        match flag {
            "v" | "volume" => self.claim_volume(slot, value, root, cwd),
            "mount" => self.claim_mount(slot, value, root, cwd),
            "env-file" | "label-file" => self.claim_file(slot, value, root, cwd, flag),
            "security-opt" => self.claim_security_opt(slot, value, root, cwd),
            "cidfile" => self.claim_cidfile(slot, value, root, cwd),
            // `--interactive` and `--detach` reach here only spelled with `=`.
            "attach" => {
                // Docker lowercases the stream name: `-a STDIN` attaches stdin.
                self.interactive |= value.eq_ignore_ascii_case("stdin");
                Ok(())
            }
            "interactive" => {
                self.interactive |= flag_bool(value);
                Ok(())
            }
            "detach" => {
                self.detach |= flag_bool(value);
                Ok(())
            }
            "p" | "publish" => {
                let typed = if flag == "p" { "-p" } else { "--publish" };
                self.publishes.push((typed, value.to_string()));
                Ok(())
            }
            "publish-all" => {
                self.publish_all |= flag_bool(value);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn local_of(
        &mut self,
        root: &Path,
        cwd: &Path,
        src: &str,
        label: &str,
        bare_is_path: bool,
    ) -> Result<Option<PathBuf>> {
        // An empty value names nothing; resolving it would yield the cwd.
        if src.is_empty() {
            return Ok(None);
        }
        let local = match classify(root, cwd, src) {
            Source::Local(local) => local,
            Source::Server => {
                self.server_refs.push(src.to_string());
                return Ok(None);
            }
            Source::Daemon if bare_is_path => absolutize(cwd, src),
            Source::Daemon => return Ok(None),
        };
        require_inside(root, &local, src, label)?;
        Ok(Some(local))
    }

    fn claim_volume(&mut self, slot: Slot, value: &str, root: &Path, cwd: &Path) -> Result<()> {
        let Some((src, rest)) = value.split_once(':') else {
            return Ok(());
        };
        let Some(local) = self.local_of(root, cwd, src, "bind mount source", false)? else {
            return Ok(());
        };
        let options = rest.split_once(':').map_or("", |(_, o)| o);
        // `ro` is case-sensitive: Docker refuses `:RO`.
        self.inputs.push(Input {
            slot,
            prefix: String::new(),
            suffix: format!(":{rest}"),
            csv_quoted: false,
            local,
            why: Why::Volume,
            writable: !options.split(',').any(|o| o == "ro"),
        });
        Ok(())
    }

    // Docker's default `type=` is `volume`.
    fn claim_mount(&mut self, slot: Slot, value: &str, root: &Path, cwd: &Path) -> Result<()> {
        let fields = csv_fields(value)?;
        let mut kind = "volume";
        let mut source = None;
        let mut writable = true;
        for (n, field) in fields.iter().enumerate() {
            // A bare option has no `=`; slicing it for a value would panic.
            let Some((key, val)) = field.text.split_once('=') else {
                writable &= !is_readonly(&field.text);
                continue;
            };
            if key.eq_ignore_ascii_case("type") {
                kind = val;
            } else if key.eq_ignore_ascii_case("source") || key.eq_ignore_ascii_case("src") {
                source = Some((n, key.len() + "=".len()));
            } else if is_readonly(key) {
                writable = !mount_bool(val);
            }
        }
        // Docker lowercases `--mount` keys and the `type=` value.
        if !kind.eq_ignore_ascii_case("bind") {
            return Ok(());
        }
        let Some((n, key_len)) = source else {
            return Ok(());
        };
        let field = &fields[n];
        let src = &field.text[key_len..];
        let Some(local) = self.local_of(root, cwd, src, "bind mount source", false)? else {
            return Ok(());
        };
        let quote = usize::from(field.quoted);
        self.inputs.push(Input {
            slot,
            prefix: value[..field.start + quote + key_len].to_string(),
            suffix: value[field.end - quote..].to_string(),
            csv_quoted: field.quoted,
            local,
            why: Why::Volume,
            writable,
        });
        Ok(())
    }

    fn claim_file(
        &mut self,
        slot: Slot,
        value: &str,
        root: &Path,
        cwd: &Path,
        flag: &str,
    ) -> Result<()> {
        let Some(local) = self.local_of(root, cwd, value, flag, true)? else {
            return Ok(());
        };
        self.inputs.push(Input {
            slot,
            prefix: String::new(),
            suffix: String::new(),
            csv_quoted: false,
            local,
            why: Why::EnvFile,
            writable: false,
        });
        Ok(())
    }

    // The CLI opens the seccomp profile itself, so it must travel like `--env-file`.
    fn claim_security_opt(
        &mut self,
        slot: Slot,
        value: &str,
        root: &Path,
        cwd: &Path,
    ) -> Result<()> {
        let Some(sep) = value.find(['=', ':']) else {
            return Ok(());
        };
        if &value[..sep] != "seccomp" {
            return Ok(());
        }
        let profile = &value[sep + 1..];
        if profile == "unconfined" {
            return Ok(());
        }
        let Some(local) = self.local_of(root, cwd, profile, "seccomp profile", true)? else {
            return Ok(());
        };
        self.inputs.push(Input {
            slot,
            prefix: value[..=sep].to_string(),
            suffix: String::new(),
            csv_quoted: false,
            local,
            why: Why::EnvFile,
            writable: false,
        });
        Ok(())
    }

    fn claim_cidfile(&mut self, slot: Slot, value: &str, root: &Path, cwd: &Path) -> Result<()> {
        let Some(local) = self.local_of(root, cwd, value, "container id file", true)? else {
            return Ok(());
        };
        // Docker refuses to overwrite a cidfile.
        if local.exists() {
            return Err(
                fail!("the container id file {} is already there", local.display())
                    .now("docker refuses to overwrite one — remove it, or name another file")
                    .into_err(),
            );
        }
        // Docker never creates the cidfile's directory, but the server-side `mkdir -p` would.
        if let Some(parent) = local.parent().filter(|p| !p.as_os_str().is_empty())
            && !parent.is_dir()
        {
            return Err(fail!(
                "the directory for the container id file is not here: {}",
                parent.display()
            )
            .now(format!("make it first: mkdir -p {}", parent.display()))
            .now("docker writes that file before it starts anything, and makes no directory for it")
            .into_err());
        }
        self.cidfile = Some(CidFile { slot, local });
        Ok(())
    }

    fn is_empty(&self) -> bool {
        self.inputs.is_empty() && self.cidfile.is_none()
    }

    fn footprint(&self, anchor: &Path, service: &str) -> Footprint {
        let mut fp = Footprint {
            anchor: anchor.to_path_buf(),
            entries: Vec::new(),
            server_refs: Vec::new(),
            whole_anchor: false,
            contexts: Vec::new(),
            pinned: Vec::new(),
            model_json: String::new(),
        };
        for input in &self.inputs {
            if let Some(seen) = fp
                .entries
                .iter_mut()
                .find(|e| e.local == input.local && e.why == input.why)
            {
                // Writable if ANY mount of the directory is.
                seen.writable |= input.writable;
                continue;
            }
            let exists = input.local.exists();
            let is_dir = if exists {
                input.local.is_dir()
            } else {
                input.why == Why::Volume
            };
            fp.whole_anchor |= is_dir && input.local == fp.anchor;
            fp.entries.push(Entry {
                local: input.local.clone(),
                is_dir,
                exists,
                empty: exists
                    && is_dir
                    && std::fs::read_dir(&input.local).is_ok_and(|mut d| d.next().is_none()),
                why: input.why,
                service: service.to_string(),
                writable: input.writable,
            });
        }
        fp.entries.sort_by(|a, b| a.local.cmp(&b.local));
        fp
    }

    fn rewrite(&self, cwd: &Path, args: &mut [String]) {
        for input in &self.inputs {
            let mut path = workdir_relative(cwd, &input.local);
            if input.csv_quoted {
                path = path.replace('"', "\"\"");
            }
            input
                .slot
                .set(args, &format!("{}{path}{}", input.prefix, input.suffix));
        }
        if let Some(cid) = &self.cidfile {
            cid.slot.set(args, &workdir_relative(cwd, &cid.local));
        }
    }
}

struct Field {
    start: usize,
    end: usize,
    text: String,
    quoted: bool,
}

// One CSV record: a quoted field may hold commas, and `""` is a literal quote.
fn csv_fields(value: &str) -> Result<Vec<Field>> {
    let bytes = value.as_bytes();
    let mut fields = Vec::new();
    let mut i = 0;
    loop {
        let start = i;
        if bytes.get(i) != Some(&b'"') {
            let end = bytes[i..]
                .iter()
                .position(|b| *b == b',')
                .map_or(bytes.len(), |p| i + p);
            let text = &value[i..end];
            if text.contains('"') {
                return Err(csv_error(
                    value,
                    "a field holds a quote it did not open with",
                ));
            }
            fields.push(Field {
                start,
                end,
                text: text.to_string(),
                quoted: false,
            });
            if end == bytes.len() {
                return Ok(fields);
            }
            i = end + 1;
            continue;
        }
        i += 1;
        let mut text = String::new();
        loop {
            let Some(rel) = bytes[i..].iter().position(|b| *b == b'"') else {
                return Err(csv_error(value, "a quoted field is never closed"));
            };
            text.push_str(&value[i..i + rel]);
            i += rel + 1;
            if bytes.get(i) != Some(&b'"') {
                break;
            }
            text.push('"');
            i += 1;
        }
        fields.push(Field {
            start,
            end: i,
            text,
            quoted: true,
        });
        match bytes.get(i) {
            Some(&b',') => i += 1,
            None => return Ok(fields),
            Some(_) => {
                return Err(csv_error(
                    value,
                    "a quoted field carries on after its closing quote",
                ));
            }
        }
    }
}

fn csv_error(value: &str, what: &str) -> anyhow::Error {
    fail!("--mount {value} is not something docker can read: {what}")
        .now("a field holding a comma is quoted WHOLE — \"source=/a,b\" — and a quote inside one is doubled")
        .now("ulak stops here rather than guess where the source ends, because a guess is the wrong machine's filesystem")
        .into_err()
}

// Docker accepts exactly true/1/false/0 for valued mount options.
fn mount_bool(val: &str) -> bool {
    matches!(val, "true" | "1")
}

// Docker folds the key, not the value.
fn is_readonly(key: &str) -> bool {
    key.eq_ignore_ascii_case("readonly") || key.eq_ignore_ascii_case("ro")
}

// pflag bools use `strconv.ParseBool`, not `--mount`'s word set.
pub(crate) fn flag_bool(val: &str) -> bool {
    matches!(val, "1" | "t" | "T" | "TRUE" | "true" | "True")
}

fn stdin_for(spec: &RunSpec, runs_container: bool) -> std::process::Stdio {
    if wants_this_terminals_stdin(spec, runs_container, std::io::stdin().is_terminal()) {
        std::process::Stdio::inherit()
    } else {
        std::process::Stdio::null()
    }
}

// Detached and `create` runs never read this terminal's stdin, even with `-i`.
fn wants_this_terminals_stdin(
    spec: &RunSpec,
    runs_container: bool,
    stdin_is_a_terminal: bool,
) -> bool {
    stdin_is_a_terminal || (runs_container && spec.interactive && !spec.detach)
}

struct Launch<'a> {
    remote: &'a Remote,
    resolved: &'a Resolved,
    spec: &'a RunSpec,
    runs_container: bool,
    forward_auto: bool,
    remap: &'a BTreeMap<u16, u16>,
}

impl Launch<'_> {
    // Planned just before ssh starts so the port probe is as fresh as possible.
    fn docker(&self, args: &[String], workdir: Option<&str>) -> Result<std::process::ExitStatus> {
        let tty = tty_for(self.resolved);
        let stdin = stdin_for(self.spec, self.runs_container);
        let secrets = self.resolved.entry.secret_flags;
        let plan = plan_ports(
            self.spec,
            self.runs_container,
            self.forward_auto,
            self.remap,
            local_port_free,
        );
        for note in &plan.notes {
            ui::warn(note);
        }
        if plan.tunnels.is_empty() {
            return self
                .remote
                .docker_with_stdin(args, workdir, tty, secrets, stdin);
        }
        ui::info(&forwarding_line(&plan.tunnels, &self.remote.ssh.dest));
        let forwards: Vec<String> = plan.tunnels.iter().map(PortTunnel::spec).collect();
        self.remote
            .docker_forwarding(args, workdir, tty, secrets, stdin, &forwards)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PortTunnel {
    local: u16,
    connect_ip: String,
    remote: u16,
}

impl PortTunnel {
    fn spec(&self) -> String {
        format!(
            "{LOOPBACK}:{}:{}:{}",
            self.local,
            bracketed(&self.connect_ip),
            self.remote
        )
    }

    fn target(&self) -> String {
        format!("{}:{}", bracketed(&self.connect_ip), self.remote)
    }
}

const LOOPBACK: &str = "127.0.0.1";

fn bracketed(ip: &str) -> String {
    if ip.contains(':') {
        format!("[{ip}]")
    } else {
        ip.to_string()
    }
}

#[derive(Debug, Default)]
struct PortPlan {
    tunnels: Vec<PortTunnel>,
    notes: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Publish {
    Pinned { host_ip: String, ports: Vec<u16> },
    Chosen,
    Protocol(String),
    Unread,
}

fn plan_ports(
    spec: &RunSpec,
    runs_container: bool,
    auto: bool,
    remap: &BTreeMap<u16, u16>,
    free: impl Fn(u16) -> bool,
) -> PortPlan {
    let mut plan = PortPlan::default();
    let asked = !spec.publishes.is_empty() || spec.publish_all;
    if !runs_container || !asked || !auto {
        return plan;
    }
    if spec.detach {
        plan.notes.push(
            "a detached run returns at once, so its published ports stay on the server — \
             run it in the foreground to have them tunnelled while it lives, use \
             `ulak docker compose` for tunnels the background service keeps, or `ssh -L`"
                .into(),
        );
        return plan;
    }
    if spec.publish_all {
        plan.notes.push(
            "-P publishes on ports the server picks, so they are not tunnelled — \
             find them with `ulak docker port <container>`"
                .into(),
        );
    }
    for (typed, value) in &spec.publishes {
        let ports = match read_publish(value) {
            Publish::Pinned { host_ip, ports } => (host_ip, ports),
            Publish::Chosen => {
                plan.notes.push(format!(
                    "{typed} {value} lets the server pick the port, so it is not tunnelled — \
                     pin one (-p 8080:80), or find it with `ulak docker port <container>`"
                ));
                continue;
            }
            Publish::Protocol(proto) => {
                plan.notes.push(format!(
                    "{typed} {value} is {proto}; only TCP is tunnelled (ssh -L carries TCP alone)"
                ));
                continue;
            }
            Publish::Unread => {
                plan.notes.push(format!(
                    "{typed} {value} is not a port mapping Ulak reads, so it is not tunnelled"
                ));
                continue;
            }
        };
        let (host_ip, ports) = ports;
        let connect_ip = if host_ip.is_empty() || host_ip == "0.0.0.0" || host_ip == "::" {
            LOOPBACK.to_string()
        } else {
            host_ip
        };
        for remote in ports {
            let tunnel = PortTunnel {
                local: remap.get(&remote).copied().unwrap_or(remote),
                connect_ip: connect_ip.clone(),
                remote,
            };
            if let Some(held) = plan.tunnels.iter().find(|t| t.local == tunnel.local) {
                if *held != tunnel {
                    plan.notes.push(format!(
                        "localhost:{} already carries {}, so {} is not tunnelled — \
                         give it another local port with [forward] remap = {{ \"{}\" = <port> }}",
                        held.local,
                        held.target(),
                        tunnel.target(),
                        tunnel.remote
                    ));
                }
                continue;
            }
            if !free(tunnel.local) {
                plan.notes.push(format!(
                    "localhost:{} cannot be bound here (in use, or a privileged port), so the \
                     server's {} is not tunnelled — free it, or move it with [forward] remap = \
                     {{ \"{}\" = <port> }}",
                    tunnel.local,
                    tunnel.target(),
                    tunnel.remote
                ));
                continue;
            }
            plan.tunnels.push(tunnel);
        }
    }
    plan
}

fn read_publish(value: &str) -> Publish {
    let (addr, proto) = match value.rsplit_once('/') {
        Some((addr, proto)) => (addr, proto),
        None => (value, "tcp"),
    };
    if !proto.eq_ignore_ascii_case("tcp") {
        return Publish::Protocol(proto.to_string());
    }
    let (host_ip, rest) = match addr.strip_prefix('[') {
        Some(bracketed) => match bracketed.split_once("]:") {
            Some((ip, rest)) => (ip, rest),
            None => return Publish::Unread,
        },
        None => match addr.matches(':').count() {
            0 | 1 => ("", addr),
            2 => addr.split_once(':').unwrap_or(("", addr)),
            _ => return Publish::Unread,
        },
    };
    let (host, container) = rest.split_once(':').unwrap_or(("", rest));
    let Some(container) = port_range(container) else {
        return Publish::Unread;
    };
    // Host port 0 means any.
    if host.is_empty() || host == "0" {
        return Publish::Chosen;
    }
    let Some(host) = port_range(host) else {
        return Publish::Unread;
    };
    // A host range against one container port is a pool docker picks a single port from.
    if host.len() != container.len() {
        return Publish::Chosen;
    }
    Publish::Pinned {
        host_ip: host_ip.to_string(),
        ports: host,
    }
}

fn port_range(text: &str) -> Option<Vec<u16>> {
    let (lo, hi) = text.split_once('-').unwrap_or((text, text));
    let (lo, hi) = (lo.parse::<u16>().ok()?, hi.parse::<u16>().ok()?);
    if lo == 0 || lo > hi || hi - lo > 512 {
        return None;
    }
    Some((lo..=hi).collect())
}

fn forwarding_line(tunnels: &[PortTunnel], dest: &str) -> String {
    let pairs: Vec<String> = tunnels
        .iter()
        .map(|t| format!("localhost:{} → {}", t.local, t.target()))
        .collect();
    format!(
        "forwarding {} on {dest} until the container exits",
        pairs.join(", ")
    )
}

fn local_port_free(port: u16) -> bool {
    TcpListener::bind((LOOPBACK, port)).is_ok()
}

// Absolute paths inside the workspace are local; outside it, the server's.
fn classify(root: &Path, cwd: &Path, src: &str) -> Source {
    if src.starts_with('~') {
        return Source::Server;
    }
    // A volume name cannot start with a dot, so any leading dot is a host path.
    if src.starts_with('.') {
        return Source::Local(absolutize(cwd, src));
    }
    if src.starts_with('/') {
        let local = absolutize(cwd, src);
        return if local.starts_with(root) {
            Source::Local(local)
        } else {
            Source::Server
        };
    }
    Source::Daemon
}

fn require_inside(root: &Path, local: &Path, raw: &str, label: &str) -> Result<()> {
    if local.starts_with(root) {
        return Ok(());
    }
    Err(fail!(
        "the {label} {raw} is a path on this machine outside the workspace {}",
        root.display()
    )
    .now("move it under the project — ulak carries the workspace, and only the workspace")
    .now("or, if you meant a directory that already exists on the server, name it absolutely or as ~/…")
    .into_err())
}

// Fold `..` by hand when canonicalize fails, or `starts_with(root)` accepts an escape.
fn absolutize(cwd: &Path, raw: &str) -> PathBuf {
    let raw = Path::new(raw);
    let joined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        cwd.join(raw)
    };
    if let Ok(real) = joined.canonicalize() {
        return real;
    }
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

// The `./` prefix matters: a bare `app:/app` is a named volume.
fn workdir_relative(cwd: &Path, target: &Path) -> String {
    let common = common_ancestor(&[cwd, target]);
    let mut rel = PathBuf::new();
    if let Ok(up) = cwd.strip_prefix(&common) {
        for _ in up.components() {
            rel.push("..");
        }
    }
    if let Ok(down) = target.strip_prefix(&common) {
        rel.push(down);
    }
    if rel.as_os_str().is_empty() {
        return ".".into();
    }
    let climbs = rel.components().next() == Some(Component::ParentDir);
    let rel = rel.to_string_lossy();
    if climbs {
        rel.into_owned()
    } else {
        format!("./{rel}")
    }
}

fn unknown_flag(flag: &str) -> anyhow::Error {
    fail!("ulak does not know whether {flag} takes a value, so it cannot find where the image starts")
        .now(format!("write it as one word — {flag}=value — and ulak does not need to know"))
        .now("then report it: the flag table is read off `docker run --help`, so a newer docker leaves it stale")
        .into_err()
}

// Not pre-created locally: an empty synced dir would pull a server-initialised database
// back and push it at the running one. Matches `footprint.rs`.
fn missing_sources_stayed_there(footprint: &Footprint, cwd: &Path) {
    let missing = sources_left_on_the_server(footprint, cwd);
    if missing.is_empty() {
        return;
    }
    ui::warn(&format!(
        "docker created {} on the SERVER — it was not here when the run started, so nothing written into it comes back",
        missing.join(", ")
    ));
    ui::dim("create it here and run again if the container writes into it");
}

fn sources_left_on_the_server(footprint: &Footprint, cwd: &Path) -> Vec<String> {
    footprint
        .entries
        .iter()
        .filter(|e| !e.exists && e.why == Why::Volume)
        .map(|e| workdir_relative(cwd, &e.local))
        .collect()
}

fn pull_home(
    project: &Project,
    footprint: &Footprint,
    ssh: &Ssh,
    held: Option<WorkspaceLock>,
) -> Result<()> {
    // Re-take the lock rather than pull into a tree the service may be syncing.
    let _lock = match held {
        Some(lock) => lock,
        None => WorkspaceLock::acquire(project.workspace_id())?,
    };
    sync::pull_back(
        project,
        footprint,
        ssh,
        true,
        &crate::proc::Budget::new(crate::proc::RECONCILE),
        None,
    )?;
    Ok(())
}

fn remote_path(project: &Project, local: &Path) -> Result<String> {
    Ok(format!(
        "{}/{}",
        project.remote_dir(),
        project.remote_rel(local)?
    ))
}

fn clear_remote_cidfile(project: &Project, ssh: &Ssh, local: &Path) -> Result<()> {
    let remote = remote_path(project, local)?;
    let parent = Path::new(&remote)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".".into());
    let out = ssh.run_script(&format!(
        "mkdir -p {} && rm -f {}",
        sh_quote(&parent),
        sh_quote(&remote)
    ))?;
    if out.status.success() {
        return Ok(());
    }
    Err(
        fail!("cannot prepare {} on the server for --cidfile", remote)
            .now("check the workspace on the server: ulak doctor")
            .into_err(),
    )
}

// Exit 3 means no file: docker never created the container.
const NO_CIDFILE: i32 = 3;

fn fetch_cidfile(project: &Project, ssh: &Ssh, local: &Path) -> Result<()> {
    let remote = remote_path(project, local)?;
    let quoted = sh_quote(&remote);
    let out = ssh.run_script(&format!(
        "[ -f {quoted} ] || exit {NO_CIDFILE}\ncat {quoted}"
    ))?;
    if out.status.code() == Some(NO_CIDFILE) {
        return Ok(());
    }
    if !out.status.success() {
        return Err(
            fail!("the container id file on the server could not be read")
                .now(format!("read it by hand: ssh {} cat {remote}", ssh.dest))
                .into_err(),
        );
    }
    std::fs::write(local, &out.stdout)
        .with_context(|| format!("cannot write {}", local.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("app/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(root.join(".env"), "A=1\n").unwrap();
        (temp, root)
    }

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| (*s).to_string()).collect()
    }

    fn parse(root: &Path, cwd: &Path, parts: &[&str]) -> RunSpec {
        RunSpec::parse(root, cwd, &argv(parts), 1).unwrap()
    }

    #[test]
    fn the_flag_table_never_puts_one_flag_on_both_sides() {
        for flag in LONG_WITH_VALUE {
            assert!(
                !LONG_WITHOUT_VALUE.contains(flag),
                "--{flag} cannot both take and not take a value"
            );
        }
        for c in SHORT_WITH_VALUE.chars() {
            assert!(!SHORT_WITHOUT_VALUE.contains(c), "-{c} is on both sides");
        }
    }

    #[test]
    fn an_absolute_bind_source_inside_the_workspace_becomes_workdir_relative() {
        let (_temp, root) = workspace();
        let mount = format!("{}:/app", root.join("app").display());
        let mut args = argv(&["run", "--rm", "-v", &mount, "alpine", "ls"]);
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();

        assert_eq!(spec.inputs.len(), 1);
        assert_eq!(spec.inputs[0].local, root.join("app"));
        spec.rewrite(&root, &mut args);
        assert_eq!(args[3], "./app:/app");
    }

    #[test]
    fn a_dotfile_bind_source_is_a_path_here_not_a_named_volume() {
        let (_temp, root) = workspace();
        for parts in [
            vec!["run", "-v", ".env:/app/.env", "alpine"],
            vec!["run", "--volume=.env:/app/.env", "alpine"],
            vec![
                "run",
                "--mount",
                "type=bind,source=.env,target=/app/.env",
                "alpine",
            ],
        ] {
            let mut args = argv(&parts);
            let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();

            assert_eq!(spec.inputs.len(), 1, "{parts:?} names one bind source");
            assert_eq!(spec.inputs[0].local, root.join(".env"), "{parts:?}");
            assert!(!spec.is_empty(), "{parts:?} must not take the fast path");

            let fp = spec.footprint(&root, "docker run");
            assert!(
                fp.filter_rules().iter().any(|r| r == "+ /.env"),
                "{parts:?} carries the file: {:?}",
                fp.filter_rules()
            );
            spec.rewrite(&root, &mut args);
            assert!(
                args.iter().any(|a| a.contains("./.env")),
                "{parts:?} was respelled: {args:?}"
            );
        }
    }

    #[test]
    fn a_relative_bind_source_keeps_its_spelling_and_joins_the_footprint() {
        let (_temp, root) = workspace();
        let mut args = argv(&["run", "-v", "./app:/app", "alpine"]);
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();
        let fp = spec.footprint(&root, "docker run");

        assert_eq!(fp.sync_dirs(), vec![root.join("app")]);
        assert_eq!(fp.entries[0].why, Why::Volume);
        assert!(fp.entries[0].writable);
        spec.rewrite(&root, &mut args);
        assert_eq!(args[2], "./app:/app");
    }

    #[test]
    fn a_source_that_climbs_out_of_the_cwd_is_respelled_from_the_cwd() {
        let (_temp, root) = workspace();
        let cwd = root.join("sub");
        let mut args = argv(&["run", "-v", "../app:/app", "alpine"]);
        let spec = RunSpec::parse(&root, &cwd, &args, 1).unwrap();

        assert_eq!(spec.inputs[0].local, root.join("app"));
        spec.rewrite(&cwd, &mut args);
        assert_eq!(args[2], "../app:/app");
    }

    #[test]
    fn a_named_volume_and_an_anonymous_one_are_left_completely_alone() {
        let (_temp, root) = workspace();
        let mut args = argv(&["run", "-v", "mydata:/var/lib/db", "-v", "/data", "alpine"]);
        let before = args.clone();
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();

        assert!(spec.is_empty(), "daemon volumes claim no local path");
        assert!(spec.server_refs.is_empty(), "and neither names a path");
        spec.rewrite(&root, &mut args);
        assert_eq!(args, before);
    }

    #[test]
    fn mount_carries_a_bind_source_and_leaves_a_volume_mount_untouched() {
        let (_temp, root) = workspace();
        let bind = format!(
            "type=bind,source={},target=/app,readonly",
            root.join("app").display()
        );
        let mut args = argv(&[
            "run",
            "--mount",
            &bind,
            "--mount",
            "type=volume,source=mydata,target=/var/lib/db",
            "--mount",
            "type=tmpfs,destination=/tmp",
            "alpine",
        ]);
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();

        assert_eq!(spec.inputs.len(), 1, "only type=bind has a local source");
        assert!(!spec.inputs[0].writable, "readonly is not writable");
        spec.rewrite(&root, &mut args);
        assert_eq!(args[2], "type=bind,source=./app,target=/app,readonly");
        assert_eq!(args[4], "type=volume,source=mydata,target=/var/lib/db");
    }

    #[test]
    fn a_mount_field_is_read_in_whatever_case_docker_reads_it_in() {
        let (_temp, root) = workspace();
        for value in [
            "TYPE=bind,SOURCE=./app,TARGET=/app,RO",
            "type=BIND,src=./app,target=/app,ReadOnly=1",
            "TyPe=BiNd,SrC=./app,TARGET=/app,READONLY=true",
        ] {
            let mut args = argv(&["run", "--mount", value, "alpine"]);
            let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();

            assert_eq!(spec.inputs.len(), 1, "{value} names one bind source");
            assert_eq!(spec.inputs[0].local, root.join("app"), "{value}");
            assert!(!spec.inputs[0].writable, "{value} is read-only to docker");
            let fp = spec.footprint(&root, "docker run");
            assert_eq!(fp.sync_dirs(), vec![root.join("app")], "{value} travels");
            spec.rewrite(&root, &mut args);
            assert_eq!(args[2], value, "the spelling is already right");
        }
        let value = format!(
            "TYPE=bind,SOURCE={},TARGET=/app",
            root.join("app").display()
        );
        let mut args = argv(&["run", "--mount", &value, "alpine"]);
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();
        spec.rewrite(&root, &mut args);
        assert_eq!(args[2], "TYPE=bind,SOURCE=./app,TARGET=/app");

        let mut args = argv(&[
            "run",
            "--mount",
            "TYPE=bind,SRC=./OutDir,TARGET=/x",
            "alpine",
        ]);
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();
        assert_eq!(spec.inputs[0].local, root.join("OutDir"));
        spec.rewrite(&root, &mut args);
        assert_eq!(args[2], "TYPE=bind,SRC=./OutDir,TARGET=/x");
    }

    #[test]
    fn mount_accepts_the_src_spelling_and_rebuilds_the_rest_byte_for_byte() {
        let (_temp, root) = workspace();
        let mut args = argv(&[
            "run",
            "--mount",
            "src=./app,type=bind,bind-propagation=rslave",
            "alpine",
        ]);
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();
        spec.rewrite(&root, &mut args);

        assert_eq!(args[2], "src=./app,type=bind,bind-propagation=rslave");
    }

    #[test]
    fn a_csv_quoted_mount_field_still_names_the_bind_source_inside_it() {
        let (_temp, root) = workspace();
        std::fs::create_dir_all(root.join("a,b")).unwrap();
        let mut args = argv(&[
            "run",
            "--mount",
            "\"source=./a,b\",type=bind,target=/x",
            "alpine",
        ]);
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();

        assert_eq!(spec.inputs.len(), 1, "one field, one bind source");
        assert_eq!(spec.inputs[0].local, root.join("a,b"));
        let fp = spec.footprint(&root, "docker run");
        assert_eq!(
            fp.sync_dirs(),
            vec![root.join("a,b")],
            "the directory travels"
        );
        spec.rewrite(&root, &mut args);
        assert_eq!(args[2], "\"source=./a,b\",type=bind,target=/x");
    }

    #[test]
    fn a_doubled_quote_inside_a_quoted_field_survives_the_respelling() {
        let (_temp, root) = workspace();
        std::fs::create_dir_all(root.join("a\"b")).unwrap();
        let mut args = argv(&[
            "run",
            "--mount",
            "type=bind,\"source=./a\"\"b\",target=/x",
            "alpine",
        ]);
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();

        assert_eq!(spec.inputs[0].local, root.join("a\"b"));
        spec.rewrite(&root, &mut args);
        assert_eq!(args[2], "type=bind,\"source=./a\"\"b\",target=/x");
    }

    #[test]
    fn a_mount_value_that_is_not_a_csv_record_is_refused_not_half_read() {
        let (_temp, root) = workspace();
        for bad in [
            "type=bind,\"source=./app",
            "type=bind,\"source=./app\"x",
            "type=bind,source=./a\"b",
        ] {
            let args = argv(&["run", "--mount", bad, "alpine"]);
            let err = RunSpec::parse(&root, &root, &args, 1).unwrap_err();
            assert!(format!("{err}").contains("docker can read"), "{bad}: {err}");
        }
    }

    #[test]
    fn a_valued_readonly_option_is_read_the_four_ways_docker_reads_it() {
        let (_temp, root) = workspace();
        for (option, writable) in [
            ("readonly=0", true),
            ("readonly=false", true),
            ("ro=0", true),
            ("readonly=1", false),
            ("readonly=true", false),
            ("readonly", false),
        ] {
            let value = format!("type=bind,source=./app,target=/app,{option}");
            let spec = parse(&root, &root, &["run", "--mount", &value, "alpine"]);
            assert_eq!(
                spec.inputs[0].writable, writable,
                "{option} is writable={writable} to docker"
            );
        }
    }

    #[test]
    fn a_mount_with_no_type_is_the_volume_docker_defaults_it_to() {
        let (_temp, root) = workspace();
        let spec = parse(
            &root,
            &root,
            &["run", "--mount", "source=./app,target=/app", "alpine"],
        );

        assert!(spec.is_empty(), "only type=bind names a path here");
    }

    #[test]
    fn a_mount_key_with_no_value_is_read_not_sliced() {
        let (_temp, root) = workspace();
        let spec = parse(
            &root,
            &root,
            &["run", "--mount", "type=bind,source", "alpine"],
        );

        assert!(spec.is_empty(), "a key with no value names nothing");
    }

    #[test]
    fn the_container_command_after_the_image_is_never_rewritten() {
        let (_temp, root) = workspace();
        let mut args = argv(&[
            "run",
            "--rm",
            "-v",
            "./app:/app",
            "alpine",
            "sh",
            "-v",
            "./app:/other",
        ]);
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();

        assert_eq!(spec.inputs.len(), 1, "the image ends the scan");
        spec.rewrite(&root, &mut args);
        assert_eq!(
            args[7], "./app:/other",
            "that path lives inside the container"
        );
    }

    #[test]
    fn a_flag_value_that_looks_like_an_image_does_not_end_the_scan() {
        let (_temp, root) = workspace();
        let args = argv(&["run", "--name", "alpine", "-v", "./app:/app", "alpine"]);
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();

        assert_eq!(spec.inputs.len(), 1);
    }

    #[test]
    fn the_inline_volume_spelling_is_rewritten_in_place() {
        let (_temp, root) = workspace();
        let mount = format!("--volume={}:/app:ro", root.join("app").display());
        let mut args = argv(&["run", &mount, "alpine"]);
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();

        assert!(!spec.inputs[0].writable, ":ro is not writable");
        spec.rewrite(&root, &mut args);
        assert_eq!(args[1], "--volume=./app:/app:ro");
    }

    #[test]
    fn a_bundled_short_flag_can_end_in_a_volume() {
        let (_temp, root) = workspace();
        for parts in [
            vec!["run", "-itv", "./app:/app", "alpine"],
            vec!["run", "-itv./app:/app", "alpine"],
            vec!["run", "-itv=./app:/app", "alpine"],
        ] {
            let mut args = argv(&parts);
            let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();
            assert_eq!(spec.inputs.len(), 1, "{parts:?} names one bind source");
            assert_eq!(spec.inputs[0].local, root.join("app"), "{parts:?}");
            spec.rewrite(&root, &mut args);
            assert!(
                args.iter().any(|a| a.ends_with("./app:/app")),
                "{parts:?} was respelled: {args:?}"
            );
        }
    }

    #[test]
    fn detach_is_seen_through_a_bundle() {
        let (_temp, root) = workspace();
        assert!(parse(&root, &root, &["run", "-itd", "alpine"]).detach);
        assert!(parse(&root, &root, &["run", "--detach", "alpine"]).detach);
        assert!(!parse(&root, &root, &["run", "-it", "alpine"]).detach);
        assert!(parse(&root, &root, &["run", "--detach=true", "alpine"]).detach);
        assert!(!parse(&root, &root, &["run", "--detach=false", "alpine"]).detach);
    }

    #[test]
    fn stdin_is_only_carried_to_a_run_that_reads_it() {
        let (_temp, root) = workspace();
        for reads in [
            vec!["run", "-i", "alpine", "cat"],
            vec!["run", "--interactive", "alpine", "cat"],
            vec!["run", "-it", "alpine", "sh"],
            vec!["run", "--interactive=true", "alpine", "cat"],
            vec!["run", "--interactive=1", "alpine", "cat"],
            vec!["run", "-iv", "./app:/app", "alpine", "cat"],
            vec!["run", "-a", "stdin", "-a", "stdout", "alpine", "cat"],
            vec!["run", "-astdin", "alpine", "cat"],
            vec!["run", "-a=stdin", "alpine", "cat"],
            vec!["run", "--attach", "STDIN", "alpine", "cat"],
            vec!["run", "--attach=stdin", "alpine", "cat"],
        ] {
            let spec = parse(&root, &root, &reads);
            assert!(
                wants_this_terminals_stdin(&spec, true, false),
                "{reads:?} reads stdin, so a pipeline into it must still arrive"
            );
        }

        for does_not in [
            vec!["run", "--rm", "alpine", "ls"],
            vec!["run", "-v", "./app:/app", "alpine", "ls"],
            vec!["run", "--interactive=false", "alpine", "ls"],
            vec!["run", "--interactive=0", "alpine", "ls"],
            vec!["run", "-a", "stdout", "-a", "stderr", "alpine", "ls"],
            vec!["run", "alpine", "sh", "-i"],
            vec!["run", "--", "alpine", "-i"],
            vec!["run", "-itd", "alpine", "sh"],
            vec!["run", "-i", "--detach", "alpine", "cat"],
            vec!["run", "-i", "--detach=true", "alpine", "cat"],
        ] {
            let spec = parse(&root, &root, &does_not);
            assert!(
                !wants_this_terminals_stdin(&spec, true, false),
                "{does_not:?} never reads stdin, and ssh would swallow it"
            );
            assert!(
                wants_this_terminals_stdin(&spec, true, true),
                "{does_not:?} must keep a terminal's stdin"
            );
        }
    }

    #[test]
    fn create_reads_no_stdin_however_interactive_the_container_will_be() {
        let (_temp, root) = workspace();
        for parts in [
            vec!["create", "-i", "alpine", "cat"],
            vec!["create", "--attach", "stdin", "alpine", "cat"],
        ] {
            let spec = parse(&root, &root, &parts);
            assert!(spec.interactive, "{parts:?} opens the container's stdin");
            assert!(
                !wants_this_terminals_stdin(&spec, false, false),
                "{parts:?} still runs nothing that could read ours"
            );
        }
    }

    #[test]
    fn an_env_file_and_a_label_file_travel_with_the_container() {
        let (_temp, root) = workspace();
        std::fs::write(root.join("labels"), "team=infra\n").unwrap();
        let mut args = argv(&[
            "run",
            "--env-file",
            ".env",
            "--label-file",
            "./labels",
            "alpine",
        ]);
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();
        let fp = spec.footprint(&root, "docker run");

        assert_eq!(fp.entries.len(), 2);
        assert!(fp.entries.iter().all(|e| !e.is_dir && e.exists));
        assert!(fp.filter_rules().iter().any(|r| r == "+ /.env"));
        spec.rewrite(&root, &mut args);
        assert_eq!(args[2], "./.env");
        assert_eq!(args[4], "./labels");
    }

    #[test]
    fn a_boolean_shorthand_may_carry_its_value_with_an_equals() {
        let (_temp, root) = workspace();
        for (parts, detach, interactive) in [
            (vec!["run", "-d=false", "alpine"], false, false),
            (vec!["run", "-d=true", "alpine"], true, false),
            (vec!["run", "-i=1", "alpine"], false, true),
            (vec!["run", "-i=0", "alpine"], false, false),
            (vec!["run", "-t=false", "alpine"], false, false),
            (vec!["run", "-id=false", "alpine"], false, true),
        ] {
            let spec = parse(&root, &root, &parts);
            assert_eq!(spec.detach, detach, "{parts:?} read the wrong detach");
            assert_eq!(
                spec.interactive, interactive,
                "{parts:?} read the wrong interactive"
            );
        }
    }

    #[test]
    fn a_seccomp_profile_travels_with_the_container() {
        let (_temp, root) = workspace();
        std::fs::write(root.join("prof.json"), "{}\n").unwrap();
        for (spelled, at, want) in [
            (
                argv(&["run", "--security-opt", "seccomp=./prof.json", "alpine"]),
                2,
                "seccomp=./prof.json",
            ),
            (
                argv(&["run", "--security-opt=seccomp=./prof.json", "alpine"]),
                1,
                "--security-opt=seccomp=./prof.json",
            ),
            (
                argv(&["run", "--security-opt", "seccomp:./prof.json", "alpine"]),
                2,
                "seccomp:./prof.json",
            ),
            (
                argv(&["create", "--security-opt", "seccomp=prof.json", "alpine"]),
                2,
                "seccomp=./prof.json",
            ),
        ] {
            let mut args = spelled.clone();
            let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();
            let fp = spec.footprint(&root, "docker run");
            assert_eq!(fp.entries.len(), 1, "{spelled:?} carried {:?}", fp.entries);
            assert!(fp.entries[0].local.ends_with("prof.json"), "{spelled:?}");
            spec.rewrite(&root, &mut args);
            assert_eq!(args[at], want, "{spelled:?} respelled wrongly");
        }
    }

    #[test]
    fn the_security_options_that_name_no_file_are_left_alone() {
        let (_temp, root) = workspace();
        for parts in [
            vec!["run", "--security-opt", "seccomp=unconfined", "alpine"],
            vec!["run", "--security-opt", "apparmor=docker-default", "alpine"],
            vec!["run", "--security-opt", "no-new-privileges", "alpine"],
            vec!["run", "--security-opt", "label=disable", "alpine"],
        ] {
            let spec = parse(&root, &root, &parts);
            assert!(
                spec.footprint(&root, "docker run").entries.is_empty(),
                "{parts:?} claimed a path it does not name"
            );
        }
    }

    #[test]
    fn an_empty_path_value_names_nothing_rather_than_the_whole_project() {
        let (_temp, root) = workspace();
        for parts in [
            vec!["run", "--env-file=", "alpine"],
            vec!["run", "--env-file", "", "alpine"],
            vec!["run", "--label-file", "", "alpine"],
            vec!["run", "--cidfile", "", "alpine"],
        ] {
            let spec = parse(&root, &root, &parts);
            assert!(spec.is_empty(), "{parts:?} names no path on this machine");
            let fp = spec.footprint(&root, "docker run");
            assert!(!fp.whole_anchor, "{parts:?} must not sync the workspace");
            assert!(fp.entries.is_empty(), "{parts:?}");
        }
    }

    #[test]
    fn a_tilde_source_is_left_for_the_server_to_resolve() {
        let (_temp, root) = workspace();
        let mut args = argv(&["run", "-v", "~/data:/data", "alpine"]);
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();

        assert!(spec.is_empty(), "the remote home is not ours to sync");
        assert_eq!(spec.server_refs, vec!["~/data".to_string()]);
        spec.rewrite(&root, &mut args);
        assert_eq!(args[2], "~/data:/data");
        for odd in ["~root/x:/y", "~:/y"] {
            let spec = parse(&root, &root, &["run", "-v", odd, "alpine"]);
            assert!(spec.is_empty(), "{odd} named nothing local");
            assert_eq!(spec.server_refs.len(), 1, "{odd} is a server reference");
        }
    }

    #[test]
    fn a_bind_source_that_was_not_here_is_placed_named_and_never_synced() {
        let (_temp, root) = workspace();
        let mut args = argv(&["run", "-v", "./out:/out", "alpine"]);
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();
        let fp = spec.footprint(&root, "docker run");

        assert_eq!(fp.entries.len(), 1);
        assert!(!fp.entries[0].exists);
        assert!(
            fp.entries[0].is_dir,
            "docker creates a missing source as a directory"
        );
        assert!(fp.filter_rules().iter().all(|r| !r.contains("out")));
        assert_eq!(
            sources_left_on_the_server(&fp, &root),
            vec!["./out".to_string()]
        );
        spec.rewrite(&root, &mut args);
        assert_eq!(args[2], "./out:/out");

        let fp = parse(&root, &root, &["run", "-v", "./app:/app", "alpine"])
            .footprint(&root, "docker run");
        assert_eq!(fp.entries.len(), 1);
        assert!(fp.entries[0].exists);
        assert!(sources_left_on_the_server(&fp, &root).is_empty());

        let fp = parse(&root, &root, &["run", "--env-file", "./nope", "alpine"])
            .footprint(&root, "docker run");
        assert_eq!(fp.entries.len(), 1);
        assert!(!fp.entries[0].exists);
        assert!(sources_left_on_the_server(&fp, &root).is_empty());
    }

    #[test]
    fn the_flag_table_agrees_with_the_client_about_the_nine_it_does_not_print() {
        for flag in [
            "net",
            "net-alias",
            "dns-opt",
            "cpu-count",
            "cpu-percent",
            "io-maxbandwidth",
            "io-maxiops",
            "kernel-memory",
        ] {
            assert!(LONG_WITH_VALUE.contains(&flag), "--{flag} takes a value");
        }
        assert!(LONG_WITHOUT_VALUE.contains(&"disable-content-trust"));
        assert_eq!(LONG_WITH_VALUE.len(), 92, "`docker run` takes 92 of these");
        assert_eq!(LONG_WITHOUT_VALUE.len(), 15, "and 15 that take no value");
        let (_temp, root) = workspace();
        let spec = parse(
            &root,
            &root,
            &["run", "--net", "host", "-v", "./app:/app", "alpine", "ls"],
        );
        assert_eq!(spec.inputs.len(), 1, "--net host no longer ends the scan");
        let spec = parse(
            &root,
            &root,
            &[
                "run",
                "--kernel-memory",
                "64m",
                "-v",
                "./app:/app",
                "alpine",
                "ls",
            ],
        );
        assert_eq!(spec.inputs.len(), 1, "--kernel-memory takes its value");
    }

    #[test]
    fn an_absolute_source_outside_the_workspace_stays_the_servers_business() {
        let (_temp, root) = workspace();
        let mut args = argv(&[
            "run",
            "-v",
            "/var/run/docker.sock:/var/run/docker.sock",
            "alpine",
        ]);
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();

        assert!(spec.is_empty());
        assert_eq!(spec.server_refs.len(), 1);
        spec.rewrite(&root, &mut args);
        assert_eq!(args[2], "/var/run/docker.sock:/var/run/docker.sock");
    }

    #[test]
    fn a_relative_source_that_escapes_the_workspace_is_refused() {
        let (_temp, root) = workspace();
        let cwd = root.join("sub");
        let args = argv(&["run", "-v", "../../elsewhere:/x", "alpine"]);
        let err = RunSpec::parse(&root, &cwd, &args, 1).unwrap_err();

        assert!(
            format!("{err}").contains("outside the workspace"),
            "the refusal has to name the reason: {err}"
        );
    }

    #[test]
    fn a_cidfile_is_an_output_and_is_respelled_like_any_other_path() {
        let (_temp, root) = workspace();
        let mut args = argv(&["run", "--cidfile", "sub/id.txt", "-d", "alpine"]);
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();

        assert_eq!(
            spec.cidfile.as_ref().unwrap().local,
            root.join("sub/id.txt")
        );
        assert!(spec.inputs.is_empty(), "an output is not synced up");
        assert!(spec.footprint(&root, "docker run").entries.is_empty());
        spec.rewrite(&root, &mut args);
        assert_eq!(args[2], "./sub/id.txt");
    }

    #[test]
    fn a_cidfile_that_is_already_here_is_refused_the_way_docker_refuses_it() {
        let (_temp, root) = workspace();
        std::fs::write(root.join("id.txt"), "stale\n").unwrap();
        let args = argv(&["run", "--cidfile", "id.txt", "alpine"]);
        let err = RunSpec::parse(&root, &root, &args, 1).unwrap_err();

        assert!(format!("{err}").contains("already there"), "{err}");
    }

    #[test]
    fn a_cidfile_whose_directory_is_not_here_is_refused_before_anything_runs() {
        let (_temp, root) = workspace();
        let args = argv(&["run", "--cidfile", "nosuchdir/id.cid", "alpine"]);
        let err = RunSpec::parse(&root, &root, &args, 1).unwrap_err();

        let said = crate::ui::flatten(&err);
        assert!(said.contains("not here"), "{said}");
        assert!(
            said.contains("mkdir -p"),
            "the refusal has to say what to do: {said}"
        );
        let args = argv(&["run", "--cidfile", "id.cid", "alpine"]);
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();
        assert_eq!(spec.cidfile.as_ref().unwrap().local, root.join("id.cid"));
    }

    #[test]
    fn a_source_mounted_twice_is_writable_if_either_mount_is() {
        let (_temp, root) = workspace();
        for parts in [
            vec!["run", "-v", "./app:/a:ro", "-v", "./app:/b", "alpine"],
            vec!["run", "-v", "./app:/a", "-v", "./app:/b:ro", "alpine"],
        ] {
            let fp = parse(&root, &root, &parts).footprint(&root, "docker run");

            assert_eq!(fp.entries.len(), 1, "{parts:?} names one directory");
            assert!(fp.entries[0].writable, "{parts:?} writes into it");
        }
    }

    #[test]
    fn mounting_the_project_itself_makes_the_whole_anchor_travel() {
        let (_temp, root) = workspace();
        let spec = parse(&root, &root, &["run", "-v", ".:/app", "alpine"]);
        let fp = spec.footprint(&root, "docker run");

        assert!(fp.whole_anchor);
        assert_eq!(fp.sync_dirs(), vec![root.clone()]);
    }

    #[test]
    fn the_nested_spelling_never_reads_the_command_path() {
        let (_temp, root) = workspace();
        let args = argv(&["container", "run", "-v", "./app:/app", "alpine"]);
        let spec = RunSpec::parse(&root, &root, &args, 2).unwrap();

        assert_eq!(spec.inputs.len(), 1);
        assert_eq!(spec.inputs[0].local, root.join("app"));
    }

    #[test]
    fn an_unknown_flag_is_refused_rather_than_guessed() {
        let (_temp, root) = workspace();
        let args = argv(&["run", "--brand-new-flag", "alpine", "-v", "./app:/app"]);
        let err = RunSpec::parse(&root, &root, &args, 1).unwrap_err();

        assert!(format!("{err}").contains("--brand-new-flag"), "{err}");
        let inline = argv(&["run", "--brand-new-flag=x", "-v", "./app:/app", "alpine"]);
        assert_eq!(
            RunSpec::parse(&root, &root, &inline, 1)
                .unwrap()
                .inputs
                .len(),
            1
        );
        for parts in [
            vec!["run", "-Z", "5", "-v", "./app:/app", "alpine"],
            vec!["run", "-itZ", "-v", "./app:/app", "alpine"],
        ] {
            let err = RunSpec::parse(&root, &root, &argv(&parts), 1).unwrap_err();
            assert!(format!("{err}").contains('Z'), "{parts:?}: {err}");
        }
    }

    #[test]
    fn a_double_dash_ends_the_flags() {
        let (_temp, root) = workspace();
        let spec = parse(&root, &root, &["run", "--", "alpine", "-v", "/app:/app"]);

        assert!(
            spec.is_empty(),
            "everything after -- belongs to docker's positionals"
        );
    }

    #[test]
    fn asking_for_help_reads_nothing_local() {
        let (_temp, root) = workspace();
        let spec = parse(&root, &root, &["run", "--help", "-v", "./app:/app"]);

        assert!(spec.is_empty());
    }

    #[test]
    fn a_path_that_is_not_there_cannot_climb_out_through_dot_dot() {
        let (_temp, root) = workspace();
        let escaped = absolutize(&root, "sub/../../gone");
        assert!(!escaped.starts_with(&root), "{}", escaped.display());
    }

    fn ports(parts: &[&str]) -> PortPlan {
        ports_with(parts, true, &BTreeMap::new(), |_| true)
    }

    fn ports_with(
        parts: &[&str],
        auto: bool,
        remap: &BTreeMap<u16, u16>,
        free: impl Fn(u16) -> bool,
    ) -> PortPlan {
        let (_temp, root) = workspace();
        plan_ports(&parse(&root, &root, parts), true, auto, remap, free)
    }

    fn tunnel(local: u16, ip: &str, remote: u16) -> PortTunnel {
        PortTunnel {
            local,
            connect_ip: ip.into(),
            remote,
        }
    }

    #[test]
    fn a_pinned_publish_is_tunnelled_from_the_same_local_port_in_every_spelling() {
        for parts in [
            vec!["run", "-p", "8080:80", "nginx"],
            vec!["run", "-p8080:80", "nginx"],
            vec!["run", "-p=8080:80", "nginx"],
            vec!["run", "-itp", "8080:80", "nginx"],
            vec!["run", "--publish", "8080:80", "nginx"],
            vec!["run", "--publish=8080:80", "nginx"],
            vec!["run", "-p", "8080:80/tcp", "nginx"],
            vec!["run", "-p", "8080:80/TCP", "nginx"],
            vec!["run", "-p", "0.0.0.0:8080:80", "nginx"],
            vec!["run", "-p", "127.0.0.1:8080:80", "nginx"],
            vec!["run", "-p", "[::]:8080:80", "nginx"],
        ] {
            let plan = ports(&parts);
            assert_eq!(
                plan.tunnels,
                vec![tunnel(8080, "127.0.0.1", 8080)],
                "{parts:?}"
            );
            assert!(plan.notes.is_empty(), "{parts:?}: {:?}", plan.notes);
            assert_eq!(plan.tunnels[0].spec(), "127.0.0.1:8080:127.0.0.1:8080");
        }
    }

    #[test]
    fn a_specific_host_ip_is_where_the_server_end_connects() {
        let plan = ports(&["run", "-p", "10.0.0.5:8080:80", "nginx"]);
        assert_eq!(plan.tunnels, vec![tunnel(8080, "10.0.0.5", 8080)]);
        let plan = ports(&["run", "-p", "[::1]:8080:80", "nginx"]);
        assert_eq!(plan.tunnels[0].spec(), "127.0.0.1:8080:[::1]:8080");
    }

    #[test]
    fn a_publish_after_the_image_belongs_to_the_container() {
        let plan = ports(&["run", "nginx", "-p", "8080:80"]);
        assert!(plan.tunnels.is_empty() && plan.notes.is_empty());
    }

    #[test]
    fn only_tcp_is_tunnelled_and_the_rest_is_named() {
        for proto in ["udp", "sctp"] {
            let value = format!("5353:53/{proto}");
            let plan = ports(&["run", "-p", &value, "-p", "8080:80", "img"]);
            assert_eq!(plan.tunnels, vec![tunnel(8080, "127.0.0.1", 8080)]);
            assert_eq!(plan.notes.len(), 1);
            assert!(
                plan.notes[0].contains(&format!("-p {value} is {proto}")),
                "{:?}",
                plan.notes
            );
        }
    }

    #[test]
    fn a_port_the_server_picks_is_named_rather_than_guessed() {
        for value in ["80", "127.0.0.1::80", "0:80", "8000-8010:80", "80-82"] {
            let plan = ports(&["run", "--publish", value, "img"]);
            assert!(plan.tunnels.is_empty(), "{value}");
            assert_eq!(plan.notes.len(), 1, "{value}");
            assert!(
                plan.notes[0].starts_with(&format!("--publish {value} lets the server pick")),
                "{:?}",
                plan.notes
            );
        }
        for parts in [
            vec!["run", "-P", "img"],
            vec!["run", "-itP", "img"],
            vec!["run", "--publish-all", "img"],
            vec!["run", "--publish-all=true", "img"],
            vec!["run", "-P=1", "img"],
        ] {
            let plan = ports(&parts);
            assert!(plan.tunnels.is_empty(), "{parts:?}");
            assert!(plan.notes[0].starts_with("-P publishes"), "{parts:?}");
        }
        assert!(
            ports(&["run", "--publish-all=false", "img"])
                .notes
                .is_empty()
        );
    }

    #[test]
    fn an_equal_length_range_is_tunnelled_port_for_port() {
        let plan = ports(&["run", "-p", "8080-8082:80-82", "img"]);
        assert_eq!(
            plan.tunnels,
            vec![
                tunnel(8080, "127.0.0.1", 8080),
                tunnel(8081, "127.0.0.1", 8081),
                tunnel(8082, "127.0.0.1", 8082),
            ]
        );
    }

    #[test]
    fn a_value_docker_will_judge_is_named_and_never_refused_here() {
        for value in [
            "web",
            "8080:http",
            "1:2:3:4",
            "[::1:8080:80",
            "8082-8080:80-82",
            "99999:80",
        ] {
            let plan = ports(&["run", "-p", value, "img"]);
            assert!(plan.tunnels.is_empty(), "{value}");
            assert!(
                plan.notes[0].contains("not a port mapping Ulak reads"),
                "{value}"
            );
        }
    }

    #[test]
    fn a_detached_run_says_its_ports_stay_on_the_server_and_opens_nothing() {
        for detached in [
            vec!["run", "-d", "-p", "8080:80", "img"],
            vec!["run", "-itd", "-p", "8080:80", "img"],
            vec!["run", "-dit", "-p", "8080:80", "img"],
            vec!["run", "-dp", "8080:80", "img"],
            vec!["run", "--detach", "--publish=8080:80", "img"],
            vec!["run", "-P", "--detach=true", "img"],
        ] {
            let plan = ports(&detached);
            assert!(plan.tunnels.is_empty(), "{detached:?}");
            assert_eq!(plan.notes.len(), 1, "{detached:?}");
            assert!(plan.notes[0].contains("stay on the server"), "{detached:?}");
        }
        assert!(ports(&["run", "-d", "img"]).notes.is_empty());
        assert_eq!(
            ports(&["run", "-d=false", "-p", "8080:80", "img"])
                .tunnels
                .len(),
            1
        );
    }

    #[test]
    fn forwarding_turned_off_opens_nothing_and_says_nothing() {
        for parts in [
            vec!["run", "-p", "8080:80", "img"],
            vec!["run", "-d", "-p", "8080:80", "img"],
            vec!["run", "-P", "-p", "53:53/udp", "img"],
        ] {
            let plan = ports_with(&parts, false, &BTreeMap::new(), |_| true);
            assert!(
                plan.tunnels.is_empty() && plan.notes.is_empty(),
                "{parts:?}"
            );
        }
    }

    #[test]
    fn create_starts_nothing_and_so_tunnels_nothing() {
        let (_temp, root) = workspace();
        let spec = parse(&root, &root, &["create", "-p", "8080:80", "img"]);
        let plan = plan_ports(&spec, false, true, &BTreeMap::new(), |_| true);
        assert!(plan.tunnels.is_empty() && plan.notes.is_empty());
    }

    #[test]
    fn a_remap_moves_only_the_local_end() {
        let remap = BTreeMap::from([(5432, 15432)]);
        let plan = ports_with(
            &["run", "-p", "5432:5432", "-p", "8080:80", "img"],
            true,
            &remap,
            |_| true,
        );
        assert_eq!(
            plan.tunnels,
            vec![
                tunnel(15432, "127.0.0.1", 5432),
                tunnel(8080, "127.0.0.1", 8080)
            ]
        );
        assert_eq!(plan.tunnels[0].spec(), "127.0.0.1:15432:127.0.0.1:5432");
        assert_eq!(
            forwarding_line(&plan.tunnels, "box"),
            "forwarding localhost:15432 → 127.0.0.1:5432, localhost:8080 → 127.0.0.1:8080 on box until the container exits"
        );
    }

    #[test]
    fn a_busy_local_port_is_skipped_by_name_and_the_rest_still_open() {
        let plan = ports_with(
            &["run", "-p", "5432:5432", "-p", "8080:80", "img"],
            true,
            &BTreeMap::new(),
            |port| port != 5432,
        );
        assert_eq!(plan.tunnels, vec![tunnel(8080, "127.0.0.1", 8080)]);
        assert_eq!(plan.notes.len(), 1);
        assert!(
            plan.notes[0].starts_with("localhost:5432 cannot be bound"),
            "{:?}",
            plan.notes
        );
        assert!(
            plan.notes[0].contains(r#"remap = { "5432" = <port> }"#),
            "{:?}",
            plan.notes
        );
    }

    #[test]
    fn the_real_probe_sees_a_port_this_process_holds() {
        let holder = TcpListener::bind((LOOPBACK, 0)).unwrap();
        let port = holder.local_addr().unwrap().port();
        assert!(!local_port_free(port));
        drop(holder);
    }

    #[test]
    fn one_local_port_is_one_tunnel_and_a_second_claim_is_named() {
        let plan = ports(&["run", "-p", "8080:80", "-p", "8080:80", "img"]);
        assert_eq!(plan.tunnels.len(), 1);
        assert!(plan.notes.is_empty(), "{:?}", plan.notes);

        let remap = BTreeMap::from([(9090, 8080)]);
        let plan = ports_with(
            &["run", "-p", "8080:80", "-p", "9090:90", "img"],
            true,
            &remap,
            |_| true,
        );
        assert_eq!(plan.tunnels, vec![tunnel(8080, "127.0.0.1", 8080)]);
        assert!(
            plan.notes[0]
                .starts_with("localhost:8080 already carries 127.0.0.1:8080, so 127.0.0.1:9090"),
            "{:?}",
            plan.notes
        );
    }

    #[test]
    fn publishing_names_no_local_path_and_so_syncs_nothing() {
        let (_temp, root) = workspace();
        let mut args = argv(&["run", "-p", "./app:80", "-v", "./app:/app", "img"]);
        let spec = RunSpec::parse(&root, &root, &args, 1).unwrap();
        assert_eq!(spec.inputs.len(), 1);
        spec.rewrite(&root, &mut args);
        assert_eq!(args[2], "./app:80");
        assert!(parse(&root, &root, &["run", "-p", "8080:80", "img"]).is_empty());
    }
}
