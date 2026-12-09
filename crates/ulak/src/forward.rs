//! Published ports brought home over an ssh child this process owns (`-S none`).

use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::compose::{self, Model};
use crate::config::{ExtraPort, ForwardCfg, ReversePort};
use crate::footprint::Footprint;
use crate::intent::{ReverseState, TunnelState};
use crate::proc;
use crate::ssh::Ssh;
use crate::ui::fail;

const SETTLE: Duration = Duration::from_secs(3);

// Inert on both ends (an unset SendEnv is not sent); it marks our children's argv for the
// orphan sweep.
const MARKER: &str = "SendEnv=ULAK_TUNNEL";

const PID_FILE: &str = "tunnels.pid";

const REVERSE_PID_FILE: &str = "reverse.pid";

// A `-R` says nothing on success: a fresh child is open once it outlives this unrefused.
const REVERSE_SETTLE: Duration = Duration::from_secs(2);

const REVERSE_RETRY: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq)]
pub struct Tunnel {
    pub local_port: u32,
    pub connect_ip: String,
    pub remote_port: u32,
    pub service: String,
}

pub struct Plan {
    pub wanted: Vec<Tunnel>,
    pub reverse: Vec<ReversePort>,
    pub warnings: Vec<String>,
}

pub fn plan(fp: &Footprint, doctor: &str, forward: &ForwardCfg) -> Result<Plan> {
    if fp.model_json.is_empty() {
        return Err(fail!("the compose model is not available yet")
            .now(format!("resolve it: {doctor}"))
            .into_err());
    }
    let model = compose::parse_model(&fp.model_json)?;
    let (wanted, mut warnings) = tunnels_from_model(&model, &forward.remap, &forward.extra);
    let (reverse, refused) = reverse_from_model(&model, &forward.reverse, &wanted);
    warnings.extend(refused);
    warnings.extend(public_exposure(&model));
    Ok(Plan {
        wanted,
        reverse,
        warnings,
    })
}

pub struct Tunnels {
    child: Option<Child>,
    open: Vec<Tunnel>,
    blocked: Vec<Tunnel>,
    pid_file: Option<PathBuf>,
}

impl Tunnels {
    pub fn open(ssh: &Ssh, stack_id: &str, wanted: Vec<Tunnel>) -> Result<Tunnels> {
        let (open, blocked): (Vec<Tunnel>, Vec<Tunnel>) = wanted
            .into_iter()
            .partition(|t| TcpListener::bind(("127.0.0.1", t.local_port as u16)).is_ok());
        if open.is_empty() {
            return Ok(Tunnels {
                child: None,
                open,
                blocked,
                pid_file: None,
            });
        }

        let mut cmd = tunnel_command(ssh, &open);
        let mut child = cmd.spawn().context("cannot spawn ssh for the tunnels")?;
        // Recorded before `settle`: a child killed before recording escapes `sweep_orphans`.
        let pid_file = remember_pid(stack_id, child.id());
        crate::audit::record_command("ssh", &cmd, None);

        // std's Child does not kill on drop; a bare `?` would leave ssh holding the ports.
        let alive = match settle(&mut child, &open) {
            Ok(alive) => alive,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                forget_pid(pid_file.as_deref());
                return Err(e);
            }
        };
        if !alive {
            let status = child.wait().ok();
            forget_pid(pid_file.as_deref());
            return Err(tunnel_failure(ssh, status));
        }
        Ok(Tunnels {
            child: Some(child),
            open,
            blocked,
            pid_file,
        })
    }

    pub fn states(&self) -> Vec<TunnelState> {
        let mut states: Vec<TunnelState> = self
            .open
            .iter()
            .map(|t| TunnelState {
                port: t.local_port,
                service: t.service.clone(),
                open: true,
                service_running: None,
                remote_port: t.reported_remote(),
            })
            .chain(self.blocked.iter().map(|t| TunnelState {
                port: t.local_port,
                service: t.service.clone(),
                open: false,
                service_running: None,
                remote_port: t.reported_remote(),
            }))
            .collect();
        states.sort_by_key(|t| t.port);
        states
    }

    pub fn blocked(&self) -> &[Tunnel] {
        &self.blocked
    }

    pub fn a_blocked_port_came_free(&self) -> bool {
        self.blocked
            .iter()
            .any(|t| TcpListener::bind(("127.0.0.1", t.local_port as u16)).is_ok())
    }

    pub fn was_running(&self) -> bool {
        self.child.is_some()
    }

    pub fn covers(&self, wanted: &[Tunnel]) -> bool {
        same_ports(self.open.iter().chain(&self.blocked), wanted)
    }

    pub fn died(&mut self) -> bool {
        match &mut self.child {
            Some(child) => child.try_wait().ok().flatten().is_some(),
            None => true,
        }
    }
}

fn same_ports<'a>(mine: impl Iterator<Item = &'a Tunnel>, wanted: &[Tunnel]) -> bool {
    let mut mine: Vec<(u32, u32, &str)> = mine
        .map(|t| (t.local_port, t.remote_port, t.service.as_str()))
        .collect();
    let mut theirs: Vec<(u32, u32, &str)> = wanted
        .iter()
        .map(|t| (t.local_port, t.remote_port, t.service.as_str()))
        .collect();
    mine.sort_unstable();
    theirs.sort_unstable();
    mine == theirs
}

impl Tunnel {
    pub fn remapped(&self) -> Option<u32> {
        (self.local_port != self.remote_port).then_some(self.remote_port)
    }

    pub fn is_extra(&self) -> bool {
        self.service.is_empty()
    }

    pub fn reported_remote(&self) -> Option<u32> {
        if self.is_extra() {
            Some(self.remote_port)
        } else {
            self.remapped()
        }
    }
}

impl Drop for Tunnels {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(path) = &self.pid_file {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn tunnel_command(ssh: &Ssh, tunnels: &[Tunnel]) -> std::process::Command {
    let mut cmd = ssh.direct_command();
    // Without it ssh skips a forward it cannot bind and still exits 0.
    cmd.args(["-o", "ExitOnForwardFailure=yes"]);
    cmd.args(["-o", MARKER]);
    cmd.arg("-N");
    for t in tunnels {
        cmd.arg("-L").arg(l_spec(t));
    }
    cmd.arg("--").arg(&ssh.dest);
    // Never `-t`, and no stdin: a backgrounded `ssh -t` eats the process group's Ctrl-C.
    cmd.stdin(Stdio::null());
    cmd
}

fn settle(child: &mut Child, tunnels: &[Tunnel]) -> Result<bool> {
    let deadline = Instant::now() + SETTLE;
    loop {
        if child
            .try_wait()
            .context("cannot poll the tunnel child")?
            .is_some()
        {
            return Ok(false);
        }
        let bound = tunnels
            .iter()
            .all(|t| TcpListener::bind(("127.0.0.1", t.local_port as u16)).is_err());
        if bound || Instant::now() >= deadline {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn tunnel_failure(ssh: &Ssh, status: Option<std::process::ExitStatus>) -> anyhow::Error {
    let code = status
        .and_then(|s| s.code())
        .map(|c| format!(" (ssh exit {c})"))
        .unwrap_or_default();
    fail!("the tunnels to {} did not open{code}", ssh.dest)
        .now("if a local port is busy, find the holder: lsof -i :<port>")
        .now(format!(
            "if the connection failed, test it: ssh -o ConnectTimeout=10 {} true",
            ssh.dest
        ))
        .into_err()
}

pub struct Reverses {
    entries: Vec<ReverseChild>,
    stack_id: String,
    pid_file: Option<PathBuf>,
}

struct ReverseChild {
    port: ReversePort,
    child: Option<Child>,
    failed: Option<Instant>,
}

impl Reverses {
    pub fn open(ssh: &Ssh, stack_id: &str, wanted: Vec<ReversePort>) -> (Reverses, Vec<String>) {
        let mut set = Reverses {
            entries: wanted
                .into_iter()
                .map(|port| ReverseChild {
                    port,
                    child: None,
                    failed: None,
                })
                .collect(),
            stack_id: stack_id.to_string(),
            pid_file: None,
        };
        let said = set.spawn(ssh, |_| true);
        (set, said)
    }

    pub fn covers(&self, wanted: &[ReversePort]) -> bool {
        let mut mine: Vec<ReversePort> = self.entries.iter().map(|e| e.port).collect();
        let mut theirs = wanted.to_vec();
        mine.sort_unstable();
        theirs.sort_unstable();
        mine == theirs
    }

    pub fn reap(&mut self, ssh: &Ssh) -> Vec<String> {
        let mut said = Vec::new();
        for e in &mut self.entries {
            let Some(child) = &mut e.child else { continue };
            let Ok(Some(status)) = child.try_wait() else {
                continue;
            };
            e.child = None;
            e.failed = Some(Instant::now());
            said.push(reverse_refused(&ssh.dest, e.port, status.code()));
        }
        if !said.is_empty() {
            self.remember();
        }
        said
    }

    pub fn revive(&mut self, ssh: &Ssh) -> (bool, Vec<String>) {
        let due = |e: &ReverseChild| {
            e.child.is_none() && e.failed.is_none_or(|at| at.elapsed() >= REVERSE_RETRY)
        };
        if !self.entries.iter().any(due) {
            return (false, Vec::new());
        }
        (true, self.spawn(ssh, due))
    }

    pub fn states(&self) -> Vec<ReverseState> {
        self.entries
            .iter()
            .map(|e| ReverseState {
                remote_port: u32::from(e.port.remote),
                local_port: u32::from(e.port.local),
                open: e.child.is_some(),
            })
            .collect()
    }

    fn spawn(&mut self, ssh: &Ssh, chosen: impl Fn(&ReverseChild) -> bool) -> Vec<String> {
        let mut said = Vec::new();
        let mut fresh = Vec::new();
        for (i, e) in self.entries.iter_mut().enumerate() {
            if e.child.is_some() || !chosen(e) {
                continue;
            }
            let mut cmd = reverse_command(ssh, e.port);
            match cmd.spawn() {
                Ok(child) => {
                    crate::audit::record_command("ssh", &cmd, None);
                    e.child = Some(child);
                    e.failed = None;
                    fresh.push(i);
                }
                Err(err) => {
                    e.failed = Some(Instant::now());
                    said.push(format!(
                        "server port {} NOT reverse-forwarded (→ localhost:{}) — cannot spawn ssh: {err}",
                        e.port.remote, e.port.local
                    ));
                }
            }
        }
        // Recorded before the settle wait, for the same reason as in `Tunnels::open`.
        self.remember();
        let deadline = Instant::now() + REVERSE_SETTLE;
        while !fresh.is_empty() && Instant::now() < deadline {
            fresh.retain(|&i| {
                self.entries[i]
                    .child
                    .as_mut()
                    .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
            });
            if fresh.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        said.extend(self.reap(ssh));
        said
    }

    fn remember(&mut self) {
        let pids: Vec<String> = self
            .entries
            .iter()
            .filter_map(|e| e.child.as_ref().map(|c| c.id().to_string()))
            .collect();
        let Some(path) = pid_path_named(&self.stack_id, REVERSE_PID_FILE) else {
            return;
        };
        if pids.is_empty() {
            let _ = std::fs::remove_file(&path);
            self.pid_file = None;
        } else if crate::invocation::write_private(&path, pids.join("\n").as_bytes()).is_ok() {
            self.pid_file = Some(path);
        }
    }
}

impl Drop for Reverses {
    fn drop(&mut self) {
        for e in &mut self.entries {
            if let Some(child) = &mut e.child {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if let Some(path) = &self.pid_file {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn reverse_refused(dest: &str, port: ReversePort, code: Option<i32>) -> String {
    let code = code.map(|c| format!(" (ssh exit {c})")).unwrap_or_default();
    format!(
        "server port {r} NOT reverse-forwarded (→ localhost:{l}) — the ssh holding it ended{code}; something on the server may already listen on 127.0.0.1:{r} (who: ssh {dest} ss -ltnp 'sport = :{r}'), or its sshd refuses forwarding (AllowTcpForwarding); retried about once a minute",
        r = port.remote,
        l = port.local
    )
}

fn reverse_command(ssh: &Ssh, port: ReversePort) -> std::process::Command {
    let mut cmd = ssh.direct_command();
    cmd.args(["-o", "ExitOnForwardFailure=yes"]);
    cmd.args(["-o", MARKER]);
    cmd.arg("-N");
    cmd.arg("-R").arg(r_spec(port));
    cmd.arg("--").arg(&ssh.dest);
    cmd.stdin(Stdio::null());
    cmd
}

// Always 127.0.0.1: an empty or wildcard bind would offer this port to the server's network
// (an sshd with `GatewayPorts yes` binds the wildcard regardless).
fn r_spec(port: ReversePort) -> String {
    format!("127.0.0.1:{}:127.0.0.1:{}", port.remote, port.local)
}

// IPv6 connect addresses need brackets, or ssh rejects the whole forwarding set.
fn l_spec(t: &Tunnel) -> String {
    let ip = if t.connect_ip.contains(':') {
        format!("[{}]", t.connect_ip)
    } else {
        t.connect_ip.clone()
    };
    format!("127.0.0.1:{}:{}:{}", t.local_port, ip, t.remote_port)
}

fn pid_path(stack_id: &str) -> Option<PathBuf> {
    pid_path_named(stack_id, PID_FILE)
}

fn pid_path_named(stack_id: &str, name: &str) -> Option<PathBuf> {
    Some(crate::intent::stack_dir(stack_id)?.join(name))
}

fn remember_pid(stack_id: &str, pid: u32) -> Option<PathBuf> {
    let path = pid_path(stack_id)?;
    crate::invocation::write_private(&path, pid.to_string().as_bytes()).ok()?;
    Some(path)
}

fn forget_pid(path: Option<&Path>) {
    if let Some(path) = path {
        let _ = std::fs::remove_file(path);
    }
}

pub fn sweep_orphans() -> usize {
    let mut swept = 0;
    for id in crate::intent::stack_ids() {
        for name in [PID_FILE, REVERSE_PID_FILE] {
            let Some(path) = pid_path_named(&id, name) else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            for pid in recorded_pids(&text) {
                // pids are recycled: only a process whose argv still carries MARKER is killed.
                if is_our_tunnel(pid) && kill(pid) {
                    swept += 1;
                }
            }
            // After the kills, not before: a sweep that is itself cut
            // short (a stopping service has seconds) must leave the
            // record for the next one to finish from.
            let _ = std::fs::remove_file(&path);
        }
    }
    swept
}

fn recorded_pids(text: &str) -> Vec<u32> {
    text.lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .collect()
}

fn is_our_tunnel(pid: u32) -> bool {
    let mut cmd = std::process::Command::new("ps");
    cmd.args(["-o", "command=", "-p", &pid.to_string()]);
    proc::run_bounded(&mut cmd, None, proc::PROBE)
        .map(|out| String::from_utf8_lossy(&out.stdout).contains(MARKER))
        .unwrap_or(false)
}

fn kill(pid: u32) -> bool {
    let mut cmd = std::process::Command::new("kill");
    cmd.arg(pid.to_string());
    let code = proc::run_bounded(&mut cmd, None, proc::PROBE)
        .ok()
        .and_then(|b| b.status.code());
    crate::audit::record_command("kill", &cmd, code);
    code == Some(0)
}

pub fn tunnels_from_model(
    model: &Model,
    remap: &BTreeMap<u16, u16>,
    extra: &[ExtraPort],
) -> (Vec<Tunnel>, Vec<String>) {
    let mut tunnels = Vec::new();
    let mut warnings = Vec::new();
    let remapped = |port: u32| {
        u16::try_from(port)
            .ok()
            .and_then(|p| remap.get(&p))
            .map_or(port, |&local| u32::from(local))
    };

    for (name, service) in &model.services {
        if service.network_mode.as_deref() == Some("host") {
            warnings.push(if extra.is_empty() {
                format!(
                    "service {name} uses network_mode: host — compose never reports its ports, so Ulak cannot see them; name them in [forward] extra (extra = [\"8080\"]) to tunnel them, or publish them with a ports: entry"
                )
            } else {
                format!(
                    "service {name} uses network_mode: host — compose never reports its ports; only the ones in [forward] extra are tunneled: {}",
                    extra
                        .iter()
                        .map(ExtraPort::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            });
        }
        for port in &service.ports {
            if let Some(proto) = &port.protocol
                && proto.eq_ignore_ascii_case("udp")
            {
                warnings.push(format!(
                    "service {name}: udp port {} skipped (ssh tunnels are TCP-only)",
                    port.published.as_deref().unwrap_or("?")
                ));
                continue;
            }
            let Some(published) = &port.published else {
                continue;
            };
            let host_ip = port.host_ip.as_deref().unwrap_or("");
            let connect_ip = if host_ip.is_empty() || host_ip == "0.0.0.0" || host_ip == "::" {
                "127.0.0.1".to_string()
            } else {
                host_ip.to_string()
            };

            let published_ports = match parse_port_or_range(published) {
                Some(p) => p,
                None => {
                    warnings.push(format!(
                        "service {name}: unparseable published port {published:?} skipped"
                    ));
                    continue;
                }
            };
            for port_no in published_ports {
                tunnels.push(Tunnel {
                    local_port: remapped(port_no),
                    connect_ip: connect_ip.clone(),
                    remote_port: port_no,
                    service: name.clone(),
                });
            }
        }
    }
    for e in extra {
        let remote = u32::from(e.remote);
        tunnels.push(Tunnel {
            local_port: e.local.map_or_else(|| remapped(remote), u32::from),
            connect_ip: "127.0.0.1".into(),
            remote_port: remote,
            service: String::new(),
        });
    }
    // On a shared local port the un-remapped publish wins, then other publishes, then extras.
    tunnels.sort_by_key(|t| (t.local_port, t.is_extra(), t.remapped().is_some()));
    let mut kept: Vec<Tunnel> = Vec::new();
    for t in tunnels {
        match kept.last() {
            Some(prev) if prev.local_port == t.local_port => {
                let same = t.is_extra()
                    && prev.remote_port == t.remote_port
                    && prev.connect_ip == t.connect_ip;
                if !same {
                    warnings.push(collision(prev, &t));
                }
            }
            _ => kept.push(t),
        }
    }
    (kept, warnings)
}

pub fn reverse_from_model(
    model: &Model,
    reverse: &[ReversePort],
    tunnels: &[Tunnel],
) -> (Vec<ReversePort>, Vec<String>) {
    if reverse.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let published: BTreeMap<u32, &str> = model
        .services
        .iter()
        .flat_map(|(name, svc)| {
            svc.ports
                .iter()
                .filter(|p| {
                    !p.protocol
                        .as_deref()
                        .is_some_and(|proto| proto.eq_ignore_ascii_case("udp"))
                })
                .filter_map(|p| p.published.as_deref())
                .filter_map(parse_port_or_range)
                .flatten()
                .map(move |port| (port, name.as_str()))
        })
        .collect();
    let mut kept = Vec::new();
    let mut warnings = Vec::new();
    for r in reverse {
        let (remote, local) = (u32::from(r.remote), u32::from(r.local));
        if let Some(service) = published.get(&remote) {
            warnings.push(format!(
                "[forward] reverse wants server port {} (→ localhost:{}), which {service} publishes there — the server cannot bind it twice; give the reverse entry another server port",
                r.remote, r.local
            ));
        } else if tunnels
            .iter()
            .any(|t| t.is_extra() && t.remote_port == remote && t.local_port == local)
        {
            warnings.push(format!(
                "[forward] reverse {r} and [forward] extra {local}:{remote} form a loop (localhost:{local} → server:{remote} → localhost:{local}) — leaving the reverse entry out; give it another server port or drop one of the two"
            ));
        } else {
            kept.push(*r);
        }
    }
    (kept, warnings)
}

fn collision(kept: &Tunnel, dropped: &Tunnel) -> String {
    if dropped.is_extra() {
        let holder = if kept.is_extra() {
            format!("the extra for server port {}", kept.remote_port)
        } else {
            kept.service.clone()
        };
        return format!(
            "[forward] extra wants local port {} for server port {}, which {holder} already takes — leaving server port {} unforwarded; give it another local port (extra = [\"<local>:{}\"])",
            dropped.local_port, dropped.remote_port, dropped.remote_port, dropped.remote_port
        );
    }
    match (kept.remapped(), dropped.remapped()) {
        (None, Some(server)) => format!(
            "[forward] remap sends server port {server} ({}) to local port {}, which {} already publishes — tunneling {} there and leaving {server} unforwarded; give server port {server} another local port",
            dropped.service, dropped.local_port, kept.service, kept.service
        ),
        _ => format!(
            "local port {} wanted by both {} and {} — tunneling {} only",
            dropped.local_port, kept.service, dropped.service, kept.service
        ),
    }
}

fn public_exposure(model: &Model) -> Vec<String> {
    let public = compose::public_ports(model);
    if public.is_empty() {
        return Vec::new();
    }
    let example = &public[0].1;
    vec![format!(
        "{} port(s) are open on EVERY interface of the server, not only its loopback: {} — bind them in compose (ports: [\"127.0.0.1:{example}:{example}\"]) and reach them through the tunnel instead",
        public.len(),
        public
            .iter()
            .map(|(svc, p)| format!("{p} ({svc})"))
            .collect::<Vec<_>>()
            .join(", ")
    )]
}

fn parse_port_or_range(text: &str) -> Option<Vec<u32>> {
    if let Some((a, b)) = text.split_once('-') {
        let (a, b) = (a.parse::<u16>().ok()?, b.parse::<u16>().ok()?);
        if a > b || b - a > 512 {
            return None;
        }
        Some((a..=b).map(u32::from).collect())
    } else {
        Some(vec![u32::from(text.parse::<u16>().ok()?)])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(json: &str) -> Model {
        compose::parse_model(json).unwrap()
    }

    fn tunnel(port: u32) -> Tunnel {
        Tunnel {
            local_port: port,
            connect_ip: "127.0.0.1".into(),
            remote_port: port,
            service: "web".into(),
        }
    }

    #[test]
    fn port_zoo() {
        let m = model(
            r#"{"services": {
                "web":   {"ports": [{"target": 80, "published": "8080", "host_ip": "127.0.0.1", "protocol": "tcp"}]},
                "db":    {"ports": [{"target": 5432, "published": "5432", "protocol": "tcp"}]},
                "range": {"ports": [{"target": 9000, "published": "9000-9002", "protocol": "tcp"}]},
                "dns":   {"ports": [{"target": 53, "published": "5353", "protocol": "udp"}]},
                "eph":   {"ports": [{"target": 6379}]},
                "tail":  {"ports": [{"target": 80, "published": "8081", "host_ip": "198.51.100.7", "protocol": "tcp"}]},
                "hostnet": {"network_mode": "host"}
            }}"#,
        );
        let (tunnels, warnings) = tunnels_from_model(&m, &BTreeMap::new(), &[]);
        let ports: Vec<u32> = tunnels.iter().map(|t| t.local_port).collect();
        assert_eq!(ports, vec![5432, 8080, 8081, 9000, 9001, 9002]);
        assert_eq!(
            tunnels
                .iter()
                .find(|t| t.local_port == 8081)
                .unwrap()
                .connect_ip,
            "198.51.100.7"
        );
        assert_eq!(
            tunnels
                .iter()
                .find(|t| t.local_port == 8080)
                .unwrap()
                .connect_ip,
            "127.0.0.1"
        );
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("udp")));
        assert!(warnings.iter().any(|w| w.contains("network_mode")));
    }

    #[test]
    fn a_host_network_service_points_at_forward_extra_not_a_command_that_no_longer_exists() {
        let m = model(r#"{"services": {"vpn": {"network_mode": "host"}}}"#);
        let (_, warnings) = tunnels_from_model(&m, &BTreeMap::new(), &[]);
        assert_eq!(warnings.len(), 1);
        assert!(
            !warnings[0].contains("ulak forward"),
            "the warning names a command that no longer exists: {warnings:?}"
        );
        assert!(
            warnings[0].contains("name them in [forward] extra"),
            "{warnings:?}"
        );

        let extra = [
            ExtraPort {
                local: None,
                remote: 8080,
            },
            ExtraPort {
                local: Some(19000),
                remote: 9000,
            },
        ];
        let (tunnels, warnings) = tunnels_from_model(&m, &BTreeMap::new(), &extra);
        assert_eq!(tunnels.len(), 2, "{tunnels:?}");
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0]
                .ends_with("only the ones in [forward] extra are tunneled: 8080, 19000:9000"),
            "{warnings:?}"
        );
    }

    #[test]
    fn ports_open_to_the_world_are_called_out() {
        let m = model(
            r#"{"services": {
                "safe": {"ports": [{"published": "8080", "host_ip": "127.0.0.1"}]},
                "open": {"ports": [{"published": "5432"}]}
            }}"#,
        );
        let w = public_exposure(&m);
        assert_eq!(w.len(), 1);
        assert!(w[0].contains("5432") && w[0].contains("open"), "{w:?}");
        assert!(!w[0].contains("8080"), "a loopback bind is not exposure");

        let m = model(
            r#"{"services": {"safe": {"ports": [{"published": "80", "host_ip": "127.0.0.1"}]}}}"#,
        );
        assert!(public_exposure(&m).is_empty());
    }

    #[test]
    fn ipv6_specs_get_brackets() {
        let t = Tunnel {
            local_port: 8080,
            connect_ip: "::1".into(),
            remote_port: 80,
            service: "w".into(),
        };
        assert_eq!(l_spec(&t), "127.0.0.1:8080:[::1]:80");
        let t4 = Tunnel {
            local_port: 8080,
            connect_ip: "127.0.0.1".into(),
            remote_port: 80,
            service: "w".into(),
        };
        assert_eq!(l_spec(&t4), "127.0.0.1:8080:127.0.0.1:80");
    }

    #[test]
    fn same_local_port_conflict_is_warned() {
        let m = model(
            r#"{"services": {
                "a": {"ports": [{"published": "8080", "host_ip": "127.0.0.1"}]},
                "b": {"ports": [{"published": "8080", "host_ip": "198.51.100.7"}]}
            }}"#,
        );
        let (tunnels, warnings) = tunnels_from_model(&m, &BTreeMap::new(), &[]);
        assert_eq!(tunnels.len(), 1);
        assert!(
            warnings.iter().any(|w| w.contains("wanted by both")),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_remap_moves_only_the_local_end_of_the_tunnel() {
        let m = model(
            r#"{"services": {
                "db":    {"ports": [{"target": 5432, "published": "5432", "host_ip": "127.0.0.1"}]},
                "web":   {"ports": [{"target": 80, "published": "8080", "host_ip": "198.51.100.7"}]},
                "range": {"ports": [{"target": 9000, "published": "9000-9001"}]}
            }}"#,
        );
        let remap = BTreeMap::from([(5432, 15432), (8080, 18080), (9001, 19001), (6379, 16379)]);
        let (tunnels, warnings) = tunnels_from_model(&m, &remap, &[]);
        assert!(
            warnings.is_empty(),
            "a remap of a port nobody publishes is silent: {warnings:?}"
        );
        let pairs: Vec<(u32, u32, &str, &str)> = tunnels
            .iter()
            .map(|t| {
                (
                    t.local_port,
                    t.remote_port,
                    t.service.as_str(),
                    t.connect_ip.as_str(),
                )
            })
            .collect();
        assert_eq!(
            pairs,
            vec![
                (9000, 9000, "range", "127.0.0.1"),
                (15432, 5432, "db", "127.0.0.1"),
                (18080, 8080, "web", "198.51.100.7"),
                (19001, 9001, "range", "127.0.0.1"),
            ]
        );
        assert_eq!(
            l_spec(&tunnels[1]),
            "127.0.0.1:15432:127.0.0.1:5432",
            "ssh binds the remapped port and still reaches the published one"
        );
        assert_eq!(tunnels[0].remapped(), None);
        assert_eq!(tunnels[1].remapped(), Some(5432));
    }

    #[test]
    fn a_remap_onto_another_services_port_leaves_that_service_its_port() {
        for (db, web) in [("db", "web"), ("zz-db", "api")] {
            let m = model(&format!(
                r#"{{"services": {{
                    "{db}":  {{"ports": [{{"published": "5432", "host_ip": "127.0.0.1"}}]}},
                    "{web}": {{"ports": [{{"published": "3000", "host_ip": "127.0.0.1"}}]}}
                }}}}"#
            ));
            let (tunnels, warnings) = tunnels_from_model(&m, &BTreeMap::from([(5432, 3000)]), &[]);
            assert_eq!(tunnels.len(), 1, "{tunnels:?}");
            assert_eq!(
                (
                    tunnels[0].local_port,
                    tunnels[0].remote_port,
                    tunnels[0].service.as_str()
                ),
                (3000, 3000, web)
            );
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            let w = &warnings[0];
            assert!(
                w.contains("[forward] remap sends server port 5432")
                    && w.contains(&format!("({db})"))
                    && w.contains(&format!("which {web} already publishes"))
                    && w.contains("give server port 5432 another local port"),
                "{w}"
            );
        }
    }

    #[test]
    fn a_remap_edit_is_a_different_tunnel_set() {
        let pair = |local, remote| Tunnel {
            local_port: local,
            connect_ip: "127.0.0.1".into(),
            remote_port: remote,
            service: "db".into(),
        };
        let live = [pair(15432, 5432), tunnel(8080)];
        assert!(same_ports(live.iter(), &[tunnel(8080), pair(15432, 5432)]));
        assert!(
            !same_ports(live.iter(), &[pair(25432, 5432), tunnel(8080)]),
            "a new local port for the same server port"
        );
        assert!(
            !same_ports(live.iter(), &[tunnel(5432), tunnel(8080)]),
            "a remap removed"
        );
        assert!(
            !same_ports([tunnel(3000)].iter(), &[pair(3000, 5432)]),
            "the same local port now carrying another server port"
        );
    }

    #[test]
    fn a_port_that_changes_owner_is_a_different_tunnel_set() {
        let extra = |port| Tunnel {
            service: String::new(),
            ..tunnel(port)
        };
        let live = [tunnel(8080)];
        let (now, _) = tunnels_from_model(
            &model(r#"{"services": {}}"#),
            &BTreeMap::new(),
            &[ExtraPort {
                local: None,
                remote: 8080,
            }],
        );
        assert_eq!(now, [extra(8080)]);
        assert!(!same_ports(live.iter(), &now), "publish gone, extra kept");
        assert!(!same_ports([extra(8080)].iter(), &live), "and back again");
        let moved = Tunnel {
            service: "api".into(),
            ..tunnel(8080)
        };
        assert!(!same_ports(live.iter(), &[moved]), "another service");
        assert!(same_ports(live.iter(), &[tunnel(8080)]));
    }

    #[test]
    fn a_remapped_port_reports_its_server_port_and_a_plain_one_does_not() {
        let holder = TcpListener::bind("127.0.0.1:0").expect("hold a port");
        let busy = holder.local_addr().unwrap().port() as u32;
        let other = TcpListener::bind("127.0.0.1:0").expect("hold another");
        let plain = other.local_addr().unwrap().port() as u32;
        let ssh = Ssh::new("example").unwrap();
        let remapped = Tunnel {
            local_port: busy,
            connect_ip: "127.0.0.1".into(),
            remote_port: 5432,
            service: "db".into(),
        };
        let t = Tunnels::open(&ssh, "test-remap-report", vec![remapped, tunnel(plain)]).unwrap();
        let states = t.states();
        let by_port = |p| states.iter().find(|s| s.port == p).unwrap();
        assert_eq!(by_port(busy).remote_port, Some(5432));
        assert_eq!(by_port(plain).remote_port, None);
        let json = serde_json::to_string(by_port(plain)).unwrap();
        assert!(
            !json.contains("remote_port"),
            "an unremapped tunnel must serialize as before: {json}"
        );
    }

    fn extra(local: Option<u16>, remote: u16) -> ExtraPort {
        ExtraPort { local, remote }
    }

    fn reverse(remote: u16, local: u16) -> ReversePort {
        ReversePort { remote, local }
    }

    #[test]
    fn extras_are_tunnels_no_service_owns_and_a_bare_one_takes_the_remap() {
        let m = model(r#"{"services": {"app": {"network_mode": "host"}}}"#);
        let remap = BTreeMap::from([(8080, 18080), (9000, 29000)]);
        let (tunnels, _) = tunnels_from_model(
            &m,
            &remap,
            &[
                extra(None, 8080),
                extra(Some(19000), 9000),
                extra(None, 6379),
            ],
        );
        let pairs: Vec<(u32, u32, &str, &str)> = tunnels
            .iter()
            .map(|t| {
                (
                    t.local_port,
                    t.remote_port,
                    t.service.as_str(),
                    t.connect_ip.as_str(),
                )
            })
            .collect();
        assert_eq!(
            pairs,
            vec![
                (6379, 6379, "", "127.0.0.1"),
                (18080, 8080, "", "127.0.0.1"),
                (19000, 9000, "", "127.0.0.1"),
            ]
        );
        assert!(tunnels.iter().all(Tunnel::is_extra));
        assert_eq!(l_spec(&tunnels[2]), "127.0.0.1:19000:127.0.0.1:9000");
    }

    #[test]
    fn an_extra_never_takes_a_published_port_and_a_duplicate_is_silent() {
        let m = model(
            r#"{"services": {
                "web": {"ports": [{"published": "8080", "host_ip": "127.0.0.1"}]},
                "db":  {"ports": [{"published": "5432", "host_ip": "127.0.0.1"}]}
            }}"#,
        );
        let (tunnels, warnings) = tunnels_from_model(
            &m,
            &BTreeMap::new(),
            &[extra(None, 8080), extra(Some(5432), 9000)],
        );
        let pairs: Vec<(u32, u32, &str)> = tunnels
            .iter()
            .map(|t| (t.local_port, t.remote_port, t.service.as_str()))
            .collect();
        assert_eq!(pairs, vec![(5432, 5432, "db"), (8080, 8080, "web")]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("[forward] extra wants local port 5432 for server port 9000")
                && warnings[0].contains("which db already takes")
                && warnings[0].contains("extra = [\"<local>:9000\"]"),
            "{warnings:?}"
        );
    }

    #[test]
    fn an_extra_always_reports_its_server_port() {
        let ex = Tunnel {
            service: String::new(),
            ..tunnel(8080)
        };
        assert_eq!(ex.reported_remote(), Some(8080));
        assert_eq!(tunnel(8080).reported_remote(), None);
        assert_eq!(
            crate::intent::forward_target(&ex.service, ex.reported_remote()),
            "server:8080"
        );
        let edit = [
            Tunnel {
                service: String::new(),
                ..tunnel(8080)
            },
            tunnel(3000),
        ];
        assert!(
            !same_ports(edit.iter(), &[tunnel(3000)]),
            "removing an extra is a different set"
        );
    }

    #[test]
    fn a_reverse_port_the_stack_publishes_is_dropped_and_named() {
        let m = model(
            r#"{"services": {
                "web": {"ports": [{"published": "8000-8001"}]},
                "dns": {"ports": [{"published": "9003", "protocol": "udp"}]}
            }}"#,
        );
        let (kept, warnings) =
            reverse_from_model(&m, &[reverse(8001, 8001), reverse(9003, 9003)], &[]);
        assert_eq!(
            kept,
            vec![reverse(9003, 9003)],
            "a udp publish leaves the tcp port to the reverse tunnel"
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("server port 8001")
                && warnings[0].contains("which web publishes there"),
            "{warnings:?}"
        );
        assert_eq!(reverse_from_model(&m, &[], &[]), (Vec::new(), Vec::new()));
    }

    #[test]
    fn a_reverse_entry_that_loops_through_an_extra_is_dropped_and_named() {
        let m = model(r#"{"services": {"web": {"ports": [{"published": "3000"}]}}}"#);
        let extra = [
            ExtraPort {
                local: Some(18080),
                remote: 8080,
            },
            ExtraPort {
                local: None,
                remote: 9000,
            },
        ];
        let remap = BTreeMap::from([(9000, 19000)]);
        let (tunnels, _) = tunnels_from_model(&m, &remap, &extra);
        let wanted = [
            reverse(8080, 18080),
            reverse(9000, 19000),
            reverse(8080, 18081),
            reverse(9001, 18080),
        ];
        let (kept, warnings) = reverse_from_model(&m, &wanted, &tunnels);
        assert_eq!(kept, vec![reverse(8080, 18081), reverse(9001, 18080)]);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].starts_with(
                "[forward] reverse 8080:18080 and [forward] extra 18080:8080 form a loop (localhost:18080 → server:8080 → localhost:18080)"
            ),
            "{warnings:?}"
        );
        assert!(
            warnings[1].contains("extra 19000:9000 form a loop"),
            "the remapped bare extra: {warnings:?}"
        );

        let (kept, warnings) = reverse_from_model(&m, &[reverse(3000, 3000)], &tunnels);
        assert!(kept.is_empty());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("which web publishes there"),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_reverse_tunnel_asks_the_server_for_its_loopback_only() {
        assert_eq!(
            r_spec(reverse(19003, 9003)),
            "127.0.0.1:19003:127.0.0.1:9003"
        );
        let ssh = Ssh::new("example").unwrap();
        let cmd = reverse_command(&ssh, reverse(9003, 9003));
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let joined = args.join(" ");
        assert!(
            joined.contains("-o ExitOnForwardFailure=yes")
                && joined.contains(&format!("-o {MARKER}"))
                && joined.contains("-N -R 127.0.0.1:9003:127.0.0.1:9003 -- example"),
            "{joined}"
        );
        assert!(
            joined.contains("-S none"),
            "never on the shared master: {joined}"
        );
        assert!(!joined.contains(" -L "), "{joined}");
    }

    #[test]
    fn a_refused_reverse_tunnel_is_reported_closed_and_retried_at_its_pace() {
        let ssh = Ssh::new("example").unwrap();
        let child = std::process::Command::new("sh")
            .args(["-c", "exit 255"])
            .spawn()
            .unwrap();
        let mut set = Reverses {
            entries: vec![ReverseChild {
                port: reverse(9003, 9003),
                child: Some(child),
                failed: None,
            }],
            stack_id: "test-reverse-reap".into(),
            pid_file: None,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let said = loop {
            let said = set.reap(&ssh);
            if !said.is_empty() || Instant::now() > deadline {
                break said;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].starts_with("server port 9003 NOT reverse-forwarded (→ localhost:9003)")
                && said[0].contains("(ssh exit 255)")
                && said[0].contains("ssh example ss -ltnp 'sport = :9003'"),
            "{said:?}"
        );
        assert_eq!(
            set.states(),
            vec![ReverseState {
                remote_port: 9003,
                local_port: 9003,
                open: false
            }]
        );
        assert!(set.reap(&ssh).is_empty(), "said once, not every tick");
        assert_eq!(
            set.revive(&ssh),
            (false, Vec::new()),
            "a port refused a moment ago waits out REVERSE_RETRY"
        );
        assert!(set.covers(&[reverse(9003, 9003)]));
        assert!(!set.covers(&[reverse(9003, 9004)]), "a new local end");
        assert!(!set.covers(&[]), "an entry removed");
    }

    #[test]
    fn a_pid_file_names_one_pid_per_line() {
        assert_eq!(recorded_pids("4242"), vec![4242]);
        assert_eq!(recorded_pids("4242\n4243\n"), vec![4242, 4243]);
        assert_eq!(recorded_pids("4242\nnope\n 17 \n"), vec![4242, 17]);
        assert!(recorded_pids("").is_empty());
    }

    #[test]
    fn numeric_published_from_json_number() {
        let m = model(r#"{"services": {"w": {"ports": [{"target": 80, "published": 8088}]}}}"#);
        let (tunnels, _) = tunnels_from_model(&m, &BTreeMap::new(), &[]);
        assert_eq!(tunnels[0].local_port, 8088);
    }

    #[test]
    fn bogus_ranges_are_skipped_with_warning() {
        let m = model(
            r#"{"services": {"w": {"ports": [{"published": "9-1"}, {"published": "1-99999"}]}}}"#,
        );
        let (tunnels, warnings) = tunnels_from_model(&m, &BTreeMap::new(), &[]);
        assert!(tunnels.is_empty());
        assert_eq!(warnings.len(), 2);
    }

    #[test]
    fn the_tunnel_argv_carries_everything_the_measurements_demand() {
        let ssh = Ssh::new("example").unwrap();
        let cmd = tunnel_command(&ssh, &[tunnel(8080)]);
        let argv: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        assert!(argv.contains(&"none".to_string()), "{argv:?}");
        assert!(argv.contains(&"ControlMaster=no".to_string()), "{argv:?}");
        assert!(
            argv.contains(&"ExitOnForwardFailure=yes".to_string()),
            "{argv:?}"
        );
        assert!(argv.contains(&MARKER.to_string()), "{argv:?}");
        assert!(argv.contains(&"ConnectTimeout=10".to_string()), "{argv:?}");
        assert!(!argv.contains(&"-t".to_string()), "{argv:?}");
    }

    #[test]
    fn a_busy_port_is_reported_rather_than_silently_dropped() {
        let holder = TcpListener::bind("127.0.0.1:0").expect("hold a port");
        let port = holder.local_addr().unwrap().port() as u32;
        let ssh = Ssh::new("example").unwrap();

        let t = Tunnels::open(&ssh, "test-busy-port", vec![tunnel(port)]).unwrap();
        let states = t.states();
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].port, port);
        assert!(!states[0].open, "a port we could not take must say so");
        assert_eq!(t.blocked().len(), 1);
    }
}
