//! The daily pair: status / clean.

use std::process::ExitCode;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::compose;
use crate::config::{self, Bound};
use crate::lockfile::WorkspaceLock;
use crate::ssh::sh_quote;
use crate::ui::{self, fail};

fn fleet() -> Result<ExitCode> {
    let s = ui::style_stdout();
    let health = crate::agent::health();
    println!("{}Ulak{} — this machine\n", s.bold, s.off);
    println!("{}service{}   {}", s.bold, s.off, health.line);

    let catalog = crate::intent::catalog();
    if catalog.is_empty() {
        println!("{}stacks{}      none yet", s.bold, s.off);
        println!("\nstart one: cd into a compose project, then ulak docker compose up -d");
        return finish_fleet(health);
    }

    let raw = crate::management::spelling() == crate::management::Spelling::Raw;
    let rows = catalog
        .iter()
        .map(|(id, desired)| {
            let rebuilt = desired.rebuild_for_stack(id);
            Row {
                live: desired.live,
                selector: crate::management::selector_in(&catalog, desired),
                destination: desired.destination.clone(),
                files: None,
                detail: row_detail(
                    desired,
                    rebuilt.is_ok(),
                    crate::intent::read_status(id).as_ref(),
                    &s,
                ),
                full: rebuilt
                    .ok()
                    .filter(|_| raw)
                    .map(|rebuilt| crate::management::in_full(desired, &rebuilt, &["status"])),
            }
        })
        .collect();
    print_stacks(rows, &s);
    println!("\ndetails for one: ulak status <name>");
    finish_fleet(health)
}

fn here(several: &crate::management::Several) -> Result<ExitCode> {
    let s = ui::style_stdout();
    let health = crate::agent::health();
    println!("{}Ulak{} — this directory\n", s.bold, s.off);
    println!("{}service{}   {}", s.bold, s.off, health.line);

    let raw = crate::management::spelling() == crate::management::Spelling::Raw;
    let listed = several.listed();
    let rows = listed
        .iter()
        .map(|stack| Row {
            live: stack.desired.live,
            selector: stack.selector.clone(),
            destination: stack.desired.destination.clone(),
            files: Some(stack.files.clone()),
            detail: row_detail(
                stack.desired,
                true,
                crate::intent::read_status(stack.stack_id).as_ref(),
                &s,
            ),
            full: raw.then(|| stack.in_full(&["status"])),
        })
        .collect();
    print_stacks(rows, &s);
    let others = crate::intent::catalog()
        .iter()
        .filter(|(id, d)| d.live && !listed.iter().any(|stack| stack.stack_id == id))
        .count();
    if others > 0 {
        println!(
            "\n{}others{}    {others} more stack(s) live on this machine   {}(all of them: ulak status, outside a project){}",
            s.bold, s.off, s.dim, s.off
        );
    }
    println!("\ndetails for one: ulak status <name>");
    finish_fleet(health)
}

struct Row {
    live: bool,
    selector: String,
    destination: String,
    files: Option<String>,
    detail: String,
    full: Option<String>,
}

fn row_detail(
    desired: &crate::intent::Desired,
    rebuilds: bool,
    status: Option<&crate::intent::Status>,
    s: &ui::Style,
) -> String {
    match (rebuilds, desired.live) {
        (false, _) => format!(
            "{}the compose file it named is gone — its workspace may still be on {}{}",
            s.dim, desired.destination, s.off
        ),
        (true, false) => match desired.updated_unix {
            0 => format!("{}not maintained{}", s.dim, s.off),
            at => format!("{}not maintained · since {}{}", s.dim, ago(at), s.off),
        },
        (true, true) => fleet_detail(status, s),
    }
}

fn print_stacks(rows: Vec<Row>, s: &ui::Style) {
    let live = rows.iter().filter(|row| row.live).count();
    println!(
        "{}stacks{}      {live} live · {} idle",
        s.bold,
        s.off,
        rows.len() - live
    );
    println!();
    for line in stack_lines(rows, s) {
        println!("{line}");
    }
}

fn stack_lines(mut rows: Vec<Row>, s: &ui::Style) -> Vec<String> {
    rows.sort_by(|a, b| {
        (!a.live, &a.selector, &a.destination).cmp(&(!b.live, &b.selector, &b.destination))
    });
    let width = |cell: &dyn Fn(&Row) -> usize| rows.iter().map(cell).max().unwrap_or(0);
    let name = width(&|row| row.selector.chars().count());
    let server = width(&|row| row.destination.chars().count());
    let files = width(&|row| row.files.as_ref().map_or(0, |f| f.chars().count()));
    rows.iter()
        .flat_map(|row| {
            let word = if row.live {
                format!("{} live{}", s.green, s.off)
            } else {
                format!("{} idle{}", s.dim, s.off)
            };
            let mut line = format!(
                "{word}  {:<name$}  {:<server$}  ",
                row.selector, row.destination
            );
            if let Some(f) = &row.files {
                line.push_str(&format!("{}{f:<files$}{}  ", s.dim, s.off));
            }
            line.push_str(&row.detail);
            let full = row
                .full
                .as_ref()
                .map(|full| format!("       {}{full}{}", s.dim, s.off));
            std::iter::once(line).chain(full)
        })
        .collect()
}

fn fleet_detail(status: Option<&crate::intent::Status>, s: &ui::Style) -> String {
    let Some(st) = status else {
        return format!("{}the service has not reported on it yet{}", s.dim, s.off);
    };
    if st.connection != "up" {
        return format!("{}link {}{}", s.red, st.connection, s.off);
    }
    let open: Vec<u32> = st
        .tunnels
        .iter()
        .filter(|t| t.open && t.service_running != Some(false))
        .map(|t| t.port)
        .collect();
    let empty = st
        .tunnels
        .iter()
        .filter(|t| t.open && t.service_running == Some(false))
        .count();
    let shut = st.tunnels.len() - open.len() - empty;
    let mut out = match open.len() {
        0 => "link up".to_string(),
        1..=3 => format!(
            "link up · {}",
            open.iter()
                .map(|p| format!("localhost:{p}"))
                .collect::<Vec<_>>()
                .join(" ")
        ),
        n => format!("link up · {n} ports home"),
    };
    if empty > 0 {
        out.push_str(&format!(
            "{} · {empty} port(s) with no container behind them{}",
            s.dim, s.off
        ));
    }
    if shut > 0 {
        out.push_str(&format!("{} · {shut} not tunneled{}", s.red, s.off));
    }
    if !st.conflicts.is_empty() {
        out.push_str(&format!(
            "{} · {} sync conflict(s){}",
            s.red,
            st.conflicts.len(),
            s.off
        ));
    }
    if let Some(note) = &st.note {
        out.push_str(&format!("\n       {}{note}{}", s.dim, s.off));
    }
    out
}

const LISTED_CONFLICTS: usize = 10;

fn conflict_lines(conflicts: &[String], s: &ui::Style) -> Vec<String> {
    let mut lines: Vec<String> = conflicts
        .iter()
        .take(LISTED_CONFLICTS)
        .enumerate()
        .map(|(i, path)| {
            let label = if i == 0 {
                format!("{}conflicts{} ", s.bold, s.off)
            } else {
                " ".repeat("conflicts ".len())
            };
            format!(
                "{label}{}{path}{}   {}(both copies kept){}",
                s.red, s.off, s.dim, s.off
            )
        })
        .collect();
    if conflicts.len() > LISTED_CONFLICTS {
        lines.push(format!(
            "{}{}+{} more{}",
            " ".repeat("conflicts ".len()),
            s.dim,
            conflicts.len() - LISTED_CONFLICTS,
            s.off
        ));
    }
    lines
}

fn tunnel_line(t: &crate::intent::TunnelState, s: &ui::Style) -> String {
    let nobody = match t.service_running {
        Some(false) => format!("   {}(no container is running for it){}", s.dim, s.off),
        _ => String::new(),
    };
    format!(
        "localhost:{} {}→{} {}{nobody}",
        t.port,
        s.dim,
        s.off,
        crate::intent::forward_target(&t.service, t.remote_port)
    )
}

fn blocked_line(t: &crate::intent::TunnelState) -> String {
    format!(
        "{} NOT tunneled ({}) — who holds it: lsof -i :{}",
        t.port,
        crate::intent::forward_target(&t.service, t.remote_port),
        t.port
    )
}

fn reverse_line(r: &crate::intent::ReverseState, s: &ui::Style) -> String {
    format!(
        "server:{} {}→{} localhost:{}",
        r.remote_port, s.dim, s.off, r.local_port
    )
}

fn reverse_refused_line(r: &crate::intent::ReverseState, dest: &str) -> String {
    format!(
        "server:{} NOT reverse-forwarded (→ localhost:{}) — the server refused it or the connection ended; who holds it there: ssh {dest} ss -ltnp 'sport = :{}'",
        r.remote_port, r.local_port, r.remote_port
    )
}

fn finish_fleet(health: crate::agent::Health) -> Result<ExitCode> {
    if let Some(problem) = health.problem {
        ui::warn(&problem);
    }
    Ok(ExitCode::SUCCESS)
}

pub fn status(globals: &[String], stack: Option<&str>, json: bool) -> Result<ExitCode> {
    let selected = match crate::management::locate(globals, "status", &[], stack)? {
        crate::management::Context::Project(selected) => selected,
        crate::management::Context::Several(several) if json => return here_json(&several),
        crate::management::Context::Several(several) => return here(&several),
        crate::management::Context::Workspace(_) | crate::management::Context::Outside if json => {
            return fleet_json();
        }
        crate::management::Context::Workspace(_) | crate::management::Context::Outside => {
            return fleet();
        }
    };
    let bound = config::bind_located(*selected)?;
    if json {
        return one_json(bound);
    }
    let Bound {
        project,
        ssh,
        dest,
        footprint,
    } = bound;
    let s = ui::style_stdout();
    let identity = project.compose_identity();
    println!("{}stack{}     {identity}", s.bold, s.off);
    println!(
        "{}local{}     {}",
        s.bold,
        s.off,
        project.inv.project_dir.display()
    );
    println!("{}compose{}   {}", s.bold, s.off, project.inv.flags_line());
    if project.anchor != project.inv.project_dir {
        println!("{}anchor{}    {}", s.bold, s.off, project.anchor.display());
    }
    let dirs = footprint.sync_dirs().len();
    let files = footprint.entries.iter().filter(|e| !e.is_dir).count();
    let server = footprint.server_refs.len();
    let mut what = format!("{dirs} dir(s) + {files} file(s)");
    if server > 0 {
        what.push_str(&format!(" · {server} server-side ref(s)"));
    }
    let doctor = crate::management::root_command(&project, &["doctor"]);
    println!("{}syncs{}     {what}   (details: {doctor})", s.bold, s.off);
    println!("{}server{}    {}", s.bold, s.off, dest);
    println!(
        "{}workspace{} {}",
        s.bold,
        s.off,
        project.remote_dir_shown()
    );

    let id = crate::intent::stack_id(&dest, &identity);
    let live = crate::intent::read_desired(&id);
    let down = crate::management::compose_command_here(&project, &["down"]);
    let up = crate::management::compose_command_here(&project, &["up", "-d"]);
    match &live {
        Some(d) if d.live => println!(
            "{}intent{}    live since {}   (ends with: {down})",
            s.bold,
            s.off,
            ago(d.updated_unix)
        ),
        _ => println!(
            "{}intent{}    not live   (start it with: {up})",
            s.bold, s.off
        ),
    }
    let live_now = live.as_ref().is_some_and(|d| d.live);
    if let Some(st) = crate::intent::read_status(&id) {
        let mut line = format!("link {}", st.connection);
        if st.last_sync_unix > 0 {
            line.push_str(&format!(" · synced {}", ago(st.last_sync_unix)));
        }
        if st.pulled_total > 0 {
            line.push_str(&format!(" · {} file(s) came back", st.pulled_total));
        }
        if !live_now {
            println!(
                "{}service{}   {}not maintained · last seen {}: {line}{}",
                s.bold,
                s.off,
                s.dim,
                ago(st.updated_unix),
                s.off
            );
        } else {
            println!("{}service{}   {line}", s.bold, s.off);
            let mut first = true;
            for t in st.tunnels.iter().filter(|t| t.open) {
                if first {
                    print!("{}tunnels{}   ", s.bold, s.off);
                    first = false;
                } else {
                    print!("          ");
                }
                println!("{}", tunnel_line(t, &s));
            }
            first = true;
            for r in st.reverse.iter().filter(|r| r.open) {
                if first {
                    print!("{}reverse{}   ", s.bold, s.off);
                    first = false;
                } else {
                    print!("          ");
                }
                println!("{}", reverse_line(r, &s));
            }
            for t in st.tunnels.iter().filter(|t| !t.open) {
                ui::warn(&blocked_line(t));
            }
            for r in st.reverse.iter().filter(|r| !r.open) {
                ui::warn(&reverse_refused_line(r, &dest));
            }
            if let Some(note) = &st.note {
                ui::warn(note);
            }
            for line in conflict_lines(&st.conflicts, &s) {
                println!("{line}");
            }
        }
    }
    let others = crate::intent::catalog()
        .iter()
        .filter(|(other, d)| d.live && *other != id)
        .count();
    if others > 0 {
        println!(
            "{}others{}    {others} more stack(s) live on this machine   {}(all of them: ulak status, outside a project){}",
            s.bold, s.off, s.dim, s.off
        );
    }

    let probe = Probe::ask(&project, &ssh, &identity)?;

    if probe.missing {
        println!();
        let sync = crate::management::root_command(&project, &["sync"]);
        ui::warn(&format!(
            "the workspace does not exist on the server yet — run: {sync}"
        ));
        return Ok(ExitCode::SUCCESS);
    }
    println!();
    for line in &probe.ps {
        println!("{line}");
    }
    match summarize_states(&probe.states) {
        Stack::Counts(line) => println!("{}{line}{}", s.dim, s.off),
        Stack::Absent => {
            ui::warn(
                "no containers for this project on the server — it has never come up here, or it was taken down",
            );
            ui::dim(&format!("start it: {up}"));
        }
        Stack::Unknown => {}
    }
    // A refused deletion set used to leave the workspace quietly out of
    // step. It says so now, every time, until it is done.
    if let Some((pending, why)) = crate::invocation::pending(&project.state_key(&dest)) {
        println!();
        let note = crate::sync::pending_note(pending, why, |tail| {
            crate::management::root_command(&project, tail)
        });
        ui::warn(&note.fact);
        ui::dim(&note.next);
    }
    if let Some(gb) = probe.disk_free_gb {
        if gb < 10 {
            ui::warn(&format!(
                "server disk low: {gb}G free — free space: ssh {dest} 'docker system prune'"
            ));
        } else {
            println!();
            println!("{}disk{}      {gb}G free on the server", s.bold, s.off);
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[derive(Debug, Serialize)]
struct StatusJson {
    scope: &'static str,
    service: crate::agent::Report,
    stacks: Vec<StackJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    others_live: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<Detail>,
}

#[derive(Debug, PartialEq, Serialize)]
struct StackJson {
    name: String,
    identity: String,
    destination: String,
    live: bool,
    state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<String>,
    declared_unix: u64,
    reported_unix: Option<u64>,
    last_sync_unix: Option<u64>,
    pulled_total: u64,
    tunnels: Vec<TunnelJson>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    reverse: Vec<ReverseJson>,
    conflicts: Vec<String>,
    note: Option<String>,
    pending_deletions: Option<usize>,
}

#[derive(Debug, PartialEq, Serialize)]
struct TunnelJson {
    local_port: u32,
    remote_port: u32,
    service: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    extra: bool,
    open: bool,
    service_running: Option<bool>,
}

#[derive(Debug, PartialEq, Serialize)]
struct ReverseJson {
    remote_port: u32,
    local_port: u32,
    open: bool,
}

fn stack_json(
    name: String,
    desired: &crate::intent::Desired,
    rebuilds: bool,
    status: Option<&crate::intent::Status>,
    pending_deletions: Option<usize>,
    files: Option<String>,
) -> StackJson {
    let state = match (rebuilds, desired.live, status) {
        (false, _, _) => "compose_missing".to_string(),
        (true, false, _) => "idle".to_string(),
        (true, true, None) => "unreported".to_string(),
        (true, true, Some(st)) => st.connection.clone(),
    };
    let current = status.filter(|_| desired.live);
    let mut tunnels: Vec<TunnelJson> = current
        .map(|st| {
            st.tunnels
                .iter()
                .map(|t| TunnelJson {
                    local_port: t.port,
                    remote_port: t.remote_port.unwrap_or(t.port),
                    service: t.service.clone(),
                    extra: t.service.is_empty(),
                    open: t.open,
                    service_running: t.service_running,
                })
                .collect()
        })
        .unwrap_or_default();
    tunnels.sort_by(|a, b| (a.local_port, &a.service).cmp(&(b.local_port, &b.service)));
    let mut reverse: Vec<ReverseJson> = current
        .map(|st| {
            st.reverse
                .iter()
                .map(|r| ReverseJson {
                    remote_port: r.remote_port,
                    local_port: r.local_port,
                    open: r.open,
                })
                .collect()
        })
        .unwrap_or_default();
    reverse.sort_by_key(|r| (r.remote_port, r.local_port));
    let mut conflicts = current.map(|st| st.conflicts.clone()).unwrap_or_default();
    conflicts.sort();
    StackJson {
        name,
        identity: desired.identity.clone(),
        destination: desired.destination.clone(),
        live: desired.live,
        state,
        files,
        declared_unix: desired.updated_unix,
        reported_unix: status.map(|st| st.updated_unix),
        last_sync_unix: status.map(|st| st.last_sync_unix).filter(|&t| t > 0),
        pulled_total: status.map_or(0, |st| st.pulled_total),
        tunnels,
        reverse,
        conflicts,
        note: current.and_then(|st| st.note.clone()),
        pending_deletions,
    }
}

fn sorted(mut stacks: Vec<StackJson>) -> Vec<StackJson> {
    stacks.sort_by(|a, b| (&a.name, &a.destination).cmp(&(&b.name, &b.destination)));
    stacks
}

fn fleet_json() -> Result<ExitCode> {
    let catalog = crate::intent::catalog();
    let stacks = catalog
        .iter()
        .map(|(id, desired)| {
            let rebuilt = desired.rebuild_for_stack(id).ok();
            let pending = rebuilt.as_ref().map(|r| {
                crate::invocation::pending_deletions(
                    &r.workspace_key.state_key(&desired.destination),
                )
            });
            stack_json(
                crate::management::selector_in(&catalog, desired),
                desired,
                rebuilt.is_some(),
                crate::intent::read_status(id).as_ref(),
                pending,
                None,
            )
        })
        .collect();
    ui::print_json(&StatusJson {
        scope: "machine",
        service: crate::agent::report(None),
        stacks: sorted(stacks),
        others_live: None,
        detail: None,
    })?;
    Ok(ExitCode::SUCCESS)
}

fn here_json(several: &crate::management::Several) -> Result<ExitCode> {
    let listed = several.listed();
    let stacks = listed
        .iter()
        .map(|stack| {
            stack_json(
                stack.selector.clone(),
                stack.desired,
                true,
                crate::intent::read_status(stack.stack_id).as_ref(),
                Some(crate::invocation::pending_deletions(&stack.state_key())),
                Some(stack.files.clone()),
            )
        })
        .collect();
    let others = crate::intent::catalog()
        .iter()
        .filter(|(id, d)| d.live && !listed.iter().any(|stack| stack.stack_id == id))
        .count();
    ui::print_json(&StatusJson {
        scope: "directory",
        service: crate::agent::report(None),
        stacks: sorted(stacks),
        others_live: Some(others),
        detail: None,
    })?;
    Ok(ExitCode::SUCCESS)
}

#[derive(Debug, Serialize)]
struct Detail {
    local: String,
    compose: String,
    anchor: Option<String>,
    syncs: Syncs,
    workspace: String,
    remote: Remote,
}

#[derive(Debug, Serialize)]
struct Syncs {
    dirs: usize,
    files: usize,
    server_refs: usize,
}

#[derive(Debug, PartialEq, Serialize)]
struct Remote {
    workspace_exists: bool,
    containers: Option<Containers>,
    disk_free_gb: Option<u64>,
}

impl Remote {
    fn of(probe: &Probe) -> Remote {
        Remote {
            workspace_exists: !probe.missing,
            containers: (!probe.missing)
                .then(|| count_states(&probe.states))
                .flatten(),
            disk_free_gb: probe.disk_free_gb,
        }
    }
}

fn one_json(bound: Bound) -> Result<ExitCode> {
    let Bound {
        project,
        ssh,
        dest,
        footprint,
    } = bound;
    let identity = project.compose_identity();
    let id = crate::intent::stack_id(&dest, &identity);
    let desired = crate::intent::read_desired(&id).unwrap_or_else(|| crate::intent::Desired {
        updated_unix: 0,
        ..crate::intent::Desired::of(&project, &dest, &identity, false)
    });
    let stack = stack_json(
        identity.clone(),
        &desired,
        true,
        crate::intent::read_status(&id).as_ref(),
        Some(crate::invocation::pending_deletions(
            &project.state_key(&dest),
        )),
        None,
    );
    let others = crate::intent::catalog()
        .iter()
        .filter(|(other, d)| d.live && *other != id)
        .count();
    let probe = Probe::ask(&project, &ssh, &identity)?;
    let detail = Detail {
        local: project.inv.project_dir.display().to_string(),
        compose: project.inv.flags_line(),
        anchor: (project.anchor != project.inv.project_dir)
            .then(|| project.anchor.display().to_string()),
        syncs: Syncs {
            dirs: footprint.sync_dirs().len(),
            files: footprint.entries.iter().filter(|e| !e.is_dir).count(),
            server_refs: footprint.server_refs.len(),
        },
        workspace: project.remote_dir_shown(),
        remote: Remote::of(&probe),
    };
    ui::print_json(&StatusJson {
        scope: "stack",
        service: crate::agent::report(None),
        stacks: vec![stack],
        others_live: Some(others),
        detail: Some(detail),
    })?;
    Ok(ExitCode::SUCCESS)
}

/// `SystemTime` on purpose: `Instant` cannot see across a laptop sleep.
fn ago(unix: u64) -> String {
    let now = crate::intent::now_unix();
    if unix == 0 || unix > now {
        return "just now".into();
    }
    let secs = now - unix;
    match secs {
        0..=90 => "just now".into(),
        91..=5399 => format!("{}m ago", secs / 60),
        5400..=172_799 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

#[derive(Debug, PartialEq)]
enum Stack {
    Counts(String),
    Absent,
    Unknown,
}

fn summarize_states(states: &str) -> Stack {
    let Some(Containers {
        total,
        running,
        exited,
        other,
    }) = count_states(states)
    else {
        return Stack::Unknown;
    };
    if total == 0 {
        return Stack::Absent;
    }
    let mut line = format!("{total} container(s): {running} running, {exited} exited");
    if other > 0 {
        line.push_str(&format!(", {other} in between"));
    }
    Stack::Counts(line)
}

fn count_states(states: &str) -> Option<Containers> {
    if states.contains("NO_ENGINE") {
        return None;
    }
    let mut c = Containers::default();
    for word in states.split_whitespace() {
        match word {
            "running" => c.running += 1,
            "exited" | "dead" => c.exited += 1,
            _ => c.other += 1,
        }
    }
    c.total = c.running + c.exited + c.other;
    Some(c)
}

#[derive(Debug, Default, PartialEq, Serialize)]
struct Containers {
    total: usize,
    running: usize,
    exited: usize,
    other: usize,
}

#[derive(Debug, PartialEq)]
struct Probe {
    missing: bool,
    ps: Vec<String>,
    states: String,
    disk_free_gb: Option<u64>,
}

impl Probe {
    fn ask(project: &config::Project, ssh: &crate::ssh::Ssh, identity: &str) -> Result<Probe> {
        let script = format!(
            "if [ -d {dir} ]; then echo ULAK_WORKSPACE_OK; else echo ULAK_WORKSPACE_MISSING; fi\n\
             (cd {dir} 2>/dev/null && docker compose -p {id} ps -a) 2>&1\n\
             echo '==ULAK:states=='\n\
             docker ps -a --filter {label} --format '{{{{.State}}}}' 2>/dev/null || echo NO_ENGINE\n\
             echo '==ULAK:disk=='\n\
             df -Pk \"$HOME\" 2>/dev/null | tail -1\n",
            dir = sh_quote(&project.remote_dir()),
            id = sh_quote(identity),
            label = sh_quote(&format!("label=com.docker.compose.project={identity}")),
        );
        let out = ssh.run_checked(&script, "reading server status")?;
        Ok(Probe::parse(&String::from_utf8_lossy(&out.stdout)))
    }

    fn parse(text: &str) -> Probe {
        let (ps_part, rest) = text.split_once("==ULAK:states==").unwrap_or((text, ""));
        let (states_part, disk_part) = rest.split_once("==ULAK:disk==").unwrap_or((rest, ""));
        Probe {
            missing: ps_part.contains("ULAK_WORKSPACE_MISSING"),
            ps: ps_part
                .lines()
                .filter(|l| *l != "ULAK_WORKSPACE_OK")
                .map(str::to_string)
                .collect(),
            states: states_part.to_string(),
            disk_free_gb: disk_part
                .split_whitespace()
                .nth(3)
                .and_then(|kb| kb.parse::<u64>().ok())
                .map(|kb| kb / (1024 * 1024)),
        }
    }
}

pub struct CleanArgs<'a> {
    pub stack: Option<&'a str>,
    pub forget: Option<&'a str>,
    pub all: bool,
    pub prune: bool,
    pub yes: bool,
}

pub fn clean(globals: &[String], args: &CleanArgs<'_>) -> Result<ExitCode> {
    match (args.forget, args.prune) {
        (Some(destination), _) if args.all => forget_everywhere(globals, destination, args.yes),
        (Some(destination), _) => forget_destination(globals, destination),
        (None, true) => prune(globals, args.yes),
        (None, false) => clean_remote(globals, args.stack),
    }
}

fn forget_destination(globals: &[String], destination: &str) -> Result<ExitCode> {
    if !globals.is_empty() {
        return Err(fail!(
            "--forget-destination selects by server, so the Compose globals `{}` would be ignored",
            globals.join(" ")
        )
        .now(format!(
            "name only the server: {}",
            crate::management::forget_command(destination)
        ))
        .into_err());
    }
    let destination = destination.trim();
    let workspaces = crate::management::declared_on(destination)?;
    // Every matching workspace is locked before the first removal, in sorted
    // order, so two overlapping forgets cannot wait on each other.
    let _locks = workspaces
        .iter()
        .map(|id| WorkspaceLock::acquire(id))
        .collect::<Result<Vec<_>>>()?;

    // Declarations FIRST: the only removal here with no data-safety consequence,
    // so a failure below still leaves the user unwedged.
    let mut report = crate::intent::Retired::default();
    for workspace_id in &workspaces {
        let part = crate::intent::retire_declarations(workspace_id, destination);
        report.stacks.extend(part.stacks);
        report.failures.extend(part.failures);
    }
    report.stacks.sort_by(|a, b| a.identity.cmp(&b.identity));
    if !report.failures.is_empty() {
        let mut error = fail!(
            "{} declaration(s) for {destination} could not be removed",
            report.failures.len()
        );
        for trouble in &report.failures {
            error = error.now(format!("{}: {}", trouble.path.display(), trouble.why));
        }
        return Err(error
            .now("remove them by hand — nothing else on this machine points at them")
            .into_err());
    }
    for workspace_id in &workspaces {
        crate::footprint::forget_cache_destination(workspace_id, destination);
    }

    let mut lines = forget_receipt(destination, &report).into_iter();
    if let Some(headline) = lines.next() {
        ui::ok(&headline);
    }
    for line in lines {
        ui::dim(&line);
    }
    Ok(ExitCode::SUCCESS)
}

fn forget_receipt(destination: &str, report: &crate::intent::Retired) -> Vec<String> {
    let mut lines = vec![format!(
        "{destination} is no longer declared here — it was not contacted, and nothing on it was deleted"
    )];
    for stack in &report.stacks {
        lines.push(if stack.live {
            format!(
                "retired {} — it was still declared live, so the service stops keeping it and closes its tunnels",
                stack.identity
            )
        } else {
            format!("retired {} — it was already idle", stack.identity)
        });
    }
    // Aimed: with the declaration gone, a bare `ulak clean` would select by today's
    // config and remove the REPLACEMENT server's workspace.
    lines.push(format!(
        "this checkout still remembers what it sent to {destination}; if that server ever answers again, remove those files properly with: {}",
        crate::management::aimed_at(destination, "ulak clean")
    ));
    lines
}

// Sweeps take locks after the answer, never across a prompt, and retire only
// declarations still exactly as listed: `up` declares before it locks.

fn forget_everywhere(globals: &[String], destination: &str, yes: bool) -> Result<ExitCode> {
    let destination = destination.trim();
    no_globals(
        globals,
        "--forget-destination selects by server",
        &crate::management::forget_all_command(destination),
    )?;
    let found = crate::management::declared_anywhere_on(destination)?;
    for line in forget_all_plan(destination, &found) {
        ui::info(&line);
    }
    agreed(
        yes,
        &format!("retire these {} declaration(s)?", found.len()),
        &format!(
            "{} --yes",
            crate::management::forget_all_command(destination)
        ),
    )?;
    let mut workspaces: Vec<String> = found
        .iter()
        .map(|(_, desired)| desired.workspace_id.clone())
        .collect();
    workspaces.sort();
    workspaces.dedup();
    let _locks = workspaces
        .iter()
        .map(|id| WorkspaceLock::acquire(id))
        .collect::<Result<Vec<_>>>()?;
    let listed: Listed<'_> = found
        .iter()
        .map(|(stack_id, desired)| (stack_id.as_str(), desired))
        .collect();
    let report = crate::intent::retire_where(|id, desired| as_listed(&listed, id, desired));
    settled(
        &report,
        &format!("declaration(s) for {destination}"),
        forget_all_line,
    )?;
    if report.stacks.is_empty() {
        ui::warn("nothing was retired — every listed declaration changed after it was listed");
        return Ok(ExitCode::SUCCESS);
    }
    for workspace_id in &workspaces {
        crate::footprint::forget_cache_destination(workspace_id, destination);
    }
    print_receipt(forget_all_receipt(
        destination,
        &report,
        crate::management::still_declared_on(destination),
    ));
    Ok(ExitCode::SUCCESS)
}

fn prune(globals: &[String], yes: bool) -> Result<ExitCode> {
    no_globals(
        globals,
        "--prune selects by missing checkout",
        "ulak clean --prune",
    )?;
    let found = crate::management::declared_but_gone();
    if found.is_empty() {
        ui::ok(NOTHING_TO_PRUNE);
        return Ok(ExitCode::SUCCESS);
    }
    for line in prune_plan(&found) {
        ui::info(&line);
    }
    agreed(
        yes,
        &format!("retire these {} declaration(s)?", found.len()),
        "ulak clean --prune --yes",
    )?;
    let mut workspaces: Vec<String> = found
        .iter()
        .map(|gone| gone.desired.workspace_id.clone())
        .collect();
    workspaces.sort();
    workspaces.dedup();
    let _locks = workspaces
        .iter()
        .map(|id| WorkspaceLock::acquire(id))
        .collect::<Result<Vec<_>>>()?;
    let listed: Listed<'_> = found
        .iter()
        .map(|gone| (gone.stack_id.as_str(), &gone.desired))
        .collect();
    let report = crate::intent::retire_where(|id, desired| {
        as_listed(&listed, id, desired) && desired.gone().is_some()
    });
    settled(&report, "stale declaration(s)", prune_line)?;
    if report.stacks.is_empty() {
        ui::warn(
            "nothing was retired — every listed declaration changed or its checkout came back",
        );
        return Ok(ExitCode::SUCCESS);
    }
    print_receipt(prune_receipt(&report));
    Ok(ExitCode::SUCCESS)
}

const NOTHING_TO_PRUNE: &str =
    "every stack declared on this machine still has its checkout — nothing to prune";

fn no_globals(globals: &[String], selects: &str, retry: &str) -> Result<()> {
    if globals.is_empty() {
        return Ok(());
    }
    Err(fail!(
        "{selects}, so the Compose globals `{}` would be ignored",
        globals.join(" ")
    )
    .now(format!("run it without them: {retry}"))
    .into_err())
}

fn agreed(yes: bool, question: &str, retry: &str) -> Result<()> {
    agreed_with(yes, || ui::confirm(question), retry)
}

fn agreed_with(yes: bool, ask: impl FnOnce() -> Result<bool>, retry: &str) -> Result<()> {
    if yes || ask()? {
        return Ok(());
    }
    Err(
        fail!("nothing was retired — that needs a yes, and none was given")
            .now(format!(
                "answer at a terminal, or say yes up front: {retry}"
            ))
            .into_err(),
    )
}

type Listed<'a> = std::collections::BTreeMap<&'a str, &'a crate::intent::Desired>;

fn as_listed(listed: &Listed<'_>, stack_id: &str, desired: &crate::intent::Desired) -> bool {
    listed.get(stack_id).is_some_and(|was| *was == desired)
}

fn settled(
    report: &crate::intent::Retired,
    what: &str,
    line: fn(&crate::intent::RetiredStack) -> String,
) -> Result<()> {
    let Err(failure) = no_failures(report, what) else {
        return Ok(());
    };
    let mut lines = partial_receipt(report, line).into_iter();
    if let Some(headline) = lines.next() {
        ui::warn(&headline);
    }
    for line in lines {
        ui::dim(&line);
    }
    Err(failure)
}

fn partial_receipt(
    report: &crate::intent::Retired,
    line: fn(&crate::intent::RetiredStack) -> String,
) -> Vec<String> {
    if report.stacks.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "{} declaration(s) were retired before the failure below — no server was contacted, and nothing on any server was deleted",
        report.stacks.len()
    )];
    lines.extend(report.stacks.iter().map(line));
    lines
}

fn no_failures(report: &crate::intent::Retired, what: &str) -> Result<()> {
    if report.failures.is_empty() {
        return Ok(());
    }
    let mut error = fail!("{} {what} could not be removed", report.failures.len());
    for trouble in &report.failures {
        error = error.now(format!("{}: {}", trouble.path.display(), trouble.why));
    }
    Err(error
        .now("remove them by hand — nothing else on this machine points at them")
        .into_err())
}

fn print_receipt(lines: Vec<String>) {
    let mut lines = lines.into_iter();
    if let Some(headline) = lines.next() {
        ui::ok(&headline);
    }
    for line in lines {
        ui::dim(&line);
    }
}

fn forget_all_plan(destination: &str, found: &[(String, crate::intent::Desired)]) -> Vec<String> {
    let width = found
        .iter()
        .map(|(_, d)| d.identity.chars().count())
        .max()
        .unwrap_or(0);
    let mut lines = vec![format!(
        "{} stack declaration(s) on {destination}, from every checkout on this machine:",
        found.len()
    )];
    for (_, desired) in found {
        let state = match (desired.live, desired.gone().is_some()) {
            (true, false) => "live",
            (false, false) => "idle",
            (true, true) => "live, checkout gone",
            (false, true) => "idle, checkout gone",
        };
        lines.push(format!(
            "  {:width$}  {}  ({state})",
            desired.identity, desired.cwd
        ));
    }
    lines.push(format!(
        "{destination} will not be contacted; files sent there and this machine's sync receipts are kept"
    ));
    lines
}

fn forget_all_line(stack: &crate::intent::RetiredStack) -> String {
    if stack.live {
        format!(
            "retired {} from {} — it was still declared live, so the service stops keeping it and closes its tunnels",
            stack.identity, stack.cwd
        )
    } else {
        format!(
            "retired {} from {} — it was already idle",
            stack.identity, stack.cwd
        )
    }
}

fn forget_all_receipt(
    destination: &str,
    report: &crate::intent::Retired,
    remaining: usize,
) -> Vec<String> {
    let mut lines = vec![if remaining == 0 {
        format!(
            "{destination} is no longer declared anywhere on this machine — it was not contacted, and nothing on it was deleted"
        )
    } else {
        format!(
            "retired {} declaration(s) on {destination} — it was not contacted, and nothing on it was deleted",
            report.stacks.len()
        )
    }];
    lines.extend(report.stacks.iter().map(forget_all_line));
    if remaining > 0 {
        lines.push(format!(
            "{remaining} declaration(s) on {destination} were made or changed after the list was shown, and stay; list and retire them with: {}",
            crate::management::forget_all_command(destination)
        ));
    }
    lines.push(format!(
        "each checkout still remembers what it sent to {destination}; if that server ever answers again, remove those files properly from each one with: {}",
        crate::management::aimed_at(destination, "ulak clean")
    ));
    lines
}

fn prune_plan(found: &[crate::management::Gone]) -> Vec<String> {
    let mut lines = vec![format!(
        "{} stack declaration(s) whose checkout is gone from this machine:",
        found.len()
    )];
    for gone in found {
        lines.push(format!(
            "  {} on {} — {} is gone{}",
            gone.desired.identity,
            gone.desired.destination,
            gone.missing.display(),
            if gone.desired.live {
                " (declared live)"
            } else {
                ""
            }
        ));
    }
    lines.push(
        "no server will be contacted; containers there keep running, and this machine's sync receipts are kept"
            .to_string(),
    );
    lines
}

fn prune_receipt(report: &crate::intent::Retired) -> Vec<String> {
    let mut lines = vec![format!(
        "retired {} stale declaration(s) — no server was contacted, and nothing on any server was deleted",
        report.stacks.len()
    )];
    lines.extend(report.stacks.iter().map(prune_line));
    lines
}

fn prune_line(stack: &crate::intent::RetiredStack) -> String {
    if stack.live {
        format!(
            "retired {} on {} — it was still declared live: the service stops keeping it and closes its tunnels, and its containers keep running; stop them with: ssh {} docker compose -p {} down",
            stack.identity,
            stack.destination,
            sh_quote(&stack.destination),
            sh_quote(&stack.identity)
        )
    } else {
        format!(
            "retired {} on {} — it was already idle",
            stack.identity, stack.destination
        )
    }
}

fn clean_remote(globals: &[String], stack: Option<&str>) -> Result<ExitCode> {
    // Must not depend on today's Compose model: a broken compose.yaml must not block cleanup.
    let project = crate::management::project(
        globals,
        "clean",
        &[],
        stack,
        crate::management::Choose::Named,
    )?;
    let dest = project.ssh_dest()?;
    let ssh = crate::ssh::Ssh::new(&dest)?;
    let workspace_id = project.workspace_id();
    let state = project.state_key(&dest);
    let _lock = WorkspaceLock::acquire(workspace_id)?;

    // One workspace can serve several Docker stacks on this destination; removing
    // it because the CURRENT identity is down would strand another running one.
    let mut live: Vec<_> = crate::intent::catalog()
        .into_iter()
        .filter(|(_, desired)| {
            desired.live && desired.workspace_id == workspace_id && desired.destination == dest
        })
        .map(|(_, desired)| desired)
        .collect();
    live.sort_by(|a, b| (&a.destination, &a.identity).cmp(&(&b.destination, &b.identity)));
    if !live.is_empty() {
        let stacks = live
            .iter()
            .map(|d| format!("{} on {}", d.identity, d.destination))
            .collect::<Vec<_>>()
            .join(", ");
        let first = &live[0];
        let stop = match first.project_for_stack(&first.stack_id()) {
            Ok(first_project) => format!(
                "stop each one first, for example: {}",
                crate::management::compose_command_here(
                    &first_project,
                    &["down", "--remove-orphans"]
                )
            ),
            Err(_) => format!(
                "stop each one first from its declaring checkout: {}",
                crate::management::aimed_at(
                    &dest,
                    &format!(
                        "ulak docker compose -p {} down --remove-orphans",
                        sh_quote(&first.identity)
                    )
                )
            ),
        };
        let clean = crate::management::root_command(&project, &["clean"]);
        return Err(fail!(
            "the workspace is still used by {} live Docker stack(s): {stacks}",
            live.len()
        )
        .now(stop)
        .now(format!("then: {clean}"))
        .now(format!(
            "or, if {dest} is gone for good: {}",
            crate::management::forget_command(&dest)
        ))
        .into_err());
    }

    // Docker's labels are the independent data-safety check: created and stopped
    // containers still hold bind mounts into the workspace.
    let labels = compose::container_labels(&ssh, None)?;
    let existing = compose::projects_using_workspace(&labels, &project.remote_workspace_root());
    if !existing.is_empty() {
        let stop = crate::management::compose_command_here_as(
            &project,
            &existing[0],
            &["down", "--remove-orphans"],
        );
        let clean = crate::management::root_command(&project, &["clean"]);
        return Err(fail!(
            "the workspace is still used by existing Docker stack(s): {}",
            existing.join(", ")
        )
        .now(format!("remove each one first, for example: {stop}"))
        .now(format!("then: {clean}"))
        .into_err());
    }

    // Resist when protect paths exist: they are server-owned DATA.
    let laid_out = crate::invocation::workspace_anchor(workspace_id, project.anchor.clone());
    let protect =
        crate::walk::rebase(&project.config.sync, &project.inv.project_dir, &laid_out).protect;
    if !protect.is_empty() {
        ui::warn(&format!(
            "protect paths live only on the server and will be DELETED with the workspace: {}",
            protect.join(", ")
        ));
        if !confirm("delete the workspace including protected data?")? {
            let clean = crate::management::root_command(&project, &["clean"]);
            return Err(fail!("clean aborted — protected data stays on the server")
                .now(format!(
                    "back it up first, e.g.: scp -r {dest}:{}/{} .",
                    project.remote_dir_shown(),
                    protect[0]
                ))
                .now(format!("or rerun and confirm: {clean}"))
                .into_err());
        }
    }

    // Containers may have written root-owned files into bind mounts; a throwaway
    // busybox container deletes as root when plain rm fails.
    let hash_dir = project.remote_workspace_root();
    let namespace_dir = project.remote_namespace_root();
    let script = format!(
        "case {dir} in .ulak/workspaces/*/*) ;; *) echo REFUSED; exit 0 ;; esac\n\
         rm -rf {dir} 2>/dev/null\n\
         if [ -e {dir} ]; then\n\
           docker run --rm -v \"$HOME/{raw_dir}:/ulak-wipe\" busybox \
             sh -c 'rm -rf /ulak-wipe/* /ulak-wipe/.[!.]* /ulak-wipe/..?*' >/dev/null 2>&1\n\
         rmdir {dir} 2>/dev/null\n\
         fi\n\
         if [ -e {dir} ]; then echo FAILED; else rmdir {namespace} 2>/dev/null; echo REMOVED; fi",
        dir = sh_quote(&hash_dir),
        namespace = sh_quote(&namespace_dir),
        raw_dir = hash_dir, // expanded inside double quotes with $HOME
    );
    let out = ssh.run_checked(&script, "cleaning the workspace")?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    if stdout.contains("REMOVED") {
        crate::invocation::forget_workspace_destination(&state, &dest);
        crate::footprint::forget_cache_destination(workspace_id, &dest);
        ui::ok(&format!("workspace removed from {dest} ({hash_dir})"));
        let volumes = crate::management::compose_command_here(&project, &["down", "--volumes"]);
        ui::dim(&format!(
            "named volumes were kept — remove them with: {volumes} (before clean)"
        ));
        Ok(ExitCode::SUCCESS)
    } else if stdout.contains("REFUSED") {
        Err(
            fail!("the workspace path looked unexpected and was NOT removed")
                .now(format!(
                    "inspect it yourself: ssh {dest} 'ls ~/.ulak/workspaces'"
                ))
                .into_err(),
        )
    } else {
        Err(fail!(
            "some files in the workspace could not be removed (container-written, foreign owner)"
        )
        .now(format!(
            "remove them as root: ssh {dest} 'sudo rm -rf ~/{hash_dir}'"
        ))
        .into_err())
    }
}

fn confirm(question: &str) -> Result<bool> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        return Ok(false);
    }
    match inquire::Confirm::new(question).with_default(false).prompt() {
        Ok(v) => Ok(v),
        Err(
            inquire::InquireError::OperationCanceled | inquire::InquireError::OperationInterrupted,
        ) => Ok(false),
        Err(e) => Err(e).context("confirmation prompt failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_receipt_says_the_server_was_never_contacted_and_nothing_there_deleted() {
        let report = crate::intent::Retired {
            stacks: vec![crate::intent::RetiredStack {
                identity: "dev-resources".into(),
                destination: "dead-server".into(),
                cwd: "/checkout".into(),
                live: true,
            }],
            failures: Vec::new(),
        };
        let said = forget_receipt("dead-server", &report).join("\n");

        assert!(said.contains("dead-server"), "{said}");
        assert!(
            said.contains("not contacted") && said.contains("nothing on it was deleted"),
            "the receipt must not read as a remote cleanup: {said}"
        );
        assert!(
            said.contains("dev-resources") && said.contains("declared live"),
            "a live stack losing its service and tunnels is the surprising half: {said}"
        );
        assert!(
            said.contains("env ULAK_HOST=dead-server ulak clean"),
            "the way back must be aimed at the retired server, or it cleans the replacement: {said}"
        );
    }

    #[test]
    fn an_idle_declaration_is_not_reported_as_losing_its_service() {
        let report = crate::intent::Retired {
            stacks: vec![crate::intent::RetiredStack {
                identity: "api".into(),
                destination: "dead-server".into(),
                cwd: "/checkout".into(),
                live: false,
            }],
            failures: Vec::new(),
        };
        let said = forget_receipt("dead-server", &report).join("\n");
        assert!(said.contains("already idle"), "{said}");
        assert!(!said.contains("closes its tunnels"), "{said}");
    }

    #[test]
    fn the_offline_forget_reaches_for_nothing() {
        let src = include_str!("commands.rs");
        let start = src
            .find("fn forget_destination(")
            .expect("the offline branch to still be a named function");
        let end = src[start..]
            .find("\nfn forget_receipt(")
            .expect("the receipt builder to still follow it")
            + start;
        let body = &src[start..end];
        assert!(
            body.len() > 400,
            "the slice went empty: {} bytes",
            body.len()
        );

        for needle in [
            "Ssh",
            "ssh_dest",
            "container_labels",
            "run_checked",
            "management::project",
            "management::locate",
            "bind_located",
            "config::bind",
        ] {
            assert!(
                !body.contains(needle),
                "`{needle}` is back in the offline forget — it now needs the server it exists to give up on"
            );
        }
    }

    #[test]
    fn the_offline_sweeps_reach_for_nothing() {
        let src = include_str!("commands.rs");
        let start = src
            .find("fn forget_everywhere(")
            .expect("the sweeps to still be named functions");
        let end = src[start..]
            .find("\nfn clean_remote(")
            .expect("the remote clean to still follow them")
            + start;
        let body = &src[start..end];
        assert!(
            body.contains("fn prune(") && body.contains("retire_where"),
            "the slice no longer covers both sweeps"
        );
        for needle in [
            "Ssh",
            "ssh_dest",
            "container_labels",
            "run_checked",
            "management::project",
            "management::locate",
            "bind_located",
            "config::bind",
            "forget_workspace_destination",
            "remove_dir_all",
        ] {
            assert!(
                !body.contains(needle),
                "`{needle}` is in an offline sweep — it now needs a server, or discards receipts"
            );
        }
    }

    fn declared(
        identity: &str,
        destination: &str,
        cwd: &str,
        live: bool,
    ) -> crate::intent::Desired {
        crate::intent::Desired {
            schema: crate::intent::SCHEMA,
            live,
            workspace_id: "abc123".into(),
            workspace_namespace: "client-a".into(),
            destination: destination.into(),
            identity: identity.into(),
            cwd: cwd.into(),
            argv_globals: Vec::new(),
            compose_env: std::collections::BTreeMap::new(),
            updated_unix: 1,
        }
    }

    fn retired(
        identity: &str,
        destination: &str,
        cwd: &str,
        live: bool,
    ) -> crate::intent::RetiredStack {
        crate::intent::RetiredStack {
            identity: identity.into(),
            destination: destination.into(),
            cwd: cwd.into(),
            live,
        }
    }

    #[test]
    fn the_machine_wide_forget_lists_each_checkout_and_promises_no_contact_before_asking() {
        let tmp = tempfile::tempdir().unwrap();
        let here = tmp.path().display().to_string();
        let deleted = tmp.path().join("removed").display().to_string();
        let found = vec![
            ("a".to_string(), declared("api", "dead-box", &here, true)),
            (
                "b".to_string(),
                declared("wt-feature", "dead-box", &deleted, false),
            ),
        ];
        let said = forget_all_plan("dead-box", &found).join("\n");
        assert!(
            said.starts_with("2 stack declaration(s) on dead-box"),
            "{said}"
        );
        assert!(
            said.contains(&format!("api         {here}  (live)")),
            "{said}"
        );
        assert!(
            said.contains(&format!("wt-feature  {deleted}  (idle, checkout gone)")),
            "{said}"
        );
        assert!(
            said.contains("will not be contacted") && said.contains("sync receipts are kept"),
            "{said}"
        );
    }

    #[test]
    fn the_machine_wide_receipt_names_every_checkout_and_aims_the_way_back() {
        let report = crate::intent::Retired {
            stacks: vec![
                retired("api", "dead-box", "/src/one", true),
                retired("web", "dead-box", "/src/two", false),
            ],
            failures: Vec::new(),
        };
        let said = forget_all_receipt("dead-box", &report, 0).join("\n");
        assert!(
            said.contains("no longer declared anywhere on this machine")
                && said.contains("not contacted")
                && said.contains("nothing on it was deleted"),
            "{said}"
        );
        assert!(
            said.contains("retired api from /src/one") && said.contains("closes its tunnels"),
            "{said}"
        );
        assert!(
            said.contains("retired web from /src/two — it was already idle"),
            "{said}"
        );
        assert!(said.contains("env ULAK_HOST=dead-box ulak clean"), "{said}");

        let said = forget_all_receipt("dead-box", &report, 1).join("\n");
        assert!(
            said.starts_with("retired 2 declaration(s) on dead-box")
                && !said.contains("no longer declared anywhere"),
            "{said}"
        );
        assert!(
            said.contains("1 declaration(s) on dead-box were made or changed after the list was shown, and stay")
                && said.contains("ulak clean --forget-destination dead-box --all"),
            "{said}"
        );
    }

    #[test]
    fn a_sweep_retires_only_the_declarations_it_listed_unchanged() {
        let shown = declared("api", "dead-box", "/src/one", true);
        let listed: Listed<'_> = [("stack-a", &shown)].into_iter().collect();
        assert!(as_listed(&listed, "stack-a", &shown.clone()));

        let appeared = declared("newstack", "dead-box", "/src/one", true);
        assert_eq!(appeared.workspace_id, shown.workspace_id);
        assert!(
            !as_listed(&listed, "stack-b", &appeared),
            "declared on the same server from a listed checkout, but never shown"
        );

        let mut declared_again = shown.clone();
        declared_again.updated_unix += 1;
        assert!(
            !as_listed(&listed, "stack-a", &declared_again),
            "the listed id, declared again after the list was shown"
        );
        assert!(!as_listed(&Listed::new(), "stack-a", &shown));
    }

    #[test]
    fn both_sweeps_select_through_the_listed_check() {
        let src = include_str!("commands.rs");
        for (name, next) in [
            ("fn forget_everywhere(", "\nfn prune("),
            ("fn prune(", "\nconst NOTHING_TO_PRUNE"),
        ] {
            let start = src
                .find(name)
                .expect("the sweep to still be a named function");
            let end = src[start..]
                .find(next)
                .expect("its neighbour to still follow")
                + start;
            let body = &src[start..end];
            let retire = body
                .find("retire_where(")
                .unwrap_or_else(|| panic!("{name} no longer retires through intent"));
            assert!(
                body[retire..].contains("as_listed(&listed, id, desired)"),
                "{name} retires more than it listed"
            );
        }
    }

    #[test]
    fn a_partial_failure_still_reports_what_was_retired() {
        let report = crate::intent::Retired {
            stacks: vec![
                retired("api", "box-1", "/src/gone", true),
                retired("web", "box-2", "/src/here", false),
            ],
            failures: vec![crate::intent::Trouble {
                path: "/state/stacks/x/desired.json".into(),
                why: "permission denied".into(),
            }],
        };
        let said = partial_receipt(&report, prune_line).join("\n");
        assert!(
            said.starts_with("2 declaration(s) were retired before the failure below"),
            "{said}"
        );
        assert!(
            said.contains("ssh box-1 docker compose -p api down"),
            "{said}"
        );
        assert!(
            said.contains("retired web on box-2 — it was already idle"),
            "{said}"
        );
        let said = partial_receipt(&report, forget_all_line).join("\n");
        assert!(said.contains("retired api from /src/gone"), "{said}");
        assert!(
            !said.contains("no longer declared anywhere"),
            "the success headline is not true after a failure: {said}"
        );

        let nothing_went = crate::intent::Retired {
            stacks: Vec::new(),
            failures: report.failures,
        };
        assert!(partial_receipt(&nothing_went, prune_line).is_empty());
        assert!(settled(&nothing_went, "stale declaration(s)", prune_line).is_err());
        assert!(settled(&crate::intent::Retired::default(), "x", prune_line).is_ok());
    }

    #[test]
    fn prune_lists_the_missing_path_and_hands_a_live_stack_its_way_to_stop() {
        let found = vec![
            crate::management::Gone {
                stack_id: "a".into(),
                desired: declared("api", "box-1", "/src/gone", true),
                missing: "/src/gone".into(),
            },
            crate::management::Gone {
                stack_id: "b".into(),
                desired: declared("web", "box-2", "/src/here", false),
                missing: "/src/here/compose.dev.yaml".into(),
            },
        ];
        let said = prune_plan(&found).join("\n");
        assert!(
            said.contains("api on box-1 — /src/gone is gone (declared live)"),
            "{said}"
        );
        assert!(
            said.contains("web on box-2 — /src/here/compose.dev.yaml is gone\n"),
            "{said}"
        );
        assert!(said.contains("no server will be contacted"), "{said}");

        let report = crate::intent::Retired {
            stacks: vec![
                retired("api", "box-1", "/src/gone", true),
                retired("web", "box-2", "/src/here", false),
            ],
            failures: Vec::new(),
        };
        let said = prune_receipt(&report).join("\n");
        assert!(said.starts_with("retired 2 stale declaration(s)"), "{said}");
        assert!(said.contains("no server was contacted"), "{said}");
        assert!(
            said.contains("ssh box-1 docker compose -p api down"),
            "a live stack keeps running there, and its owner needs the way to stop it: {said}"
        );
        assert!(
            said.contains("retired web on box-2 — it was already idle"),
            "{said}"
        );
    }

    #[test]
    fn a_sweep_needs_yes_up_front_or_at_the_prompt() {
        assert!(agreed_with(true, || panic!("--yes must not ask"), "x").is_ok());
        assert!(agreed_with(false, || Ok(true), "x").is_ok());
        let refused = agreed_with(false, || Ok(false), "ulak clean --prune --yes").unwrap_err();
        let text = ui::flatten(&refused);
        assert!(text.contains("nothing was retired"), "{text}");
        assert!(text.contains("ulak clean --prune --yes"), "{text}");
    }

    #[test]
    fn compose_globals_are_refused_by_the_sweeps_with_the_command_that_works() {
        assert!(
            no_globals(
                &[],
                "--prune selects by missing checkout",
                "ulak clean --prune"
            )
            .is_ok()
        );
        let globals = vec!["-f".to_string(), "compose.yaml".to_string()];
        let text = ui::flatten(
            &no_globals(
                &globals,
                "--prune selects by missing checkout",
                "ulak clean --prune",
            )
            .unwrap_err(),
        );
        assert!(
            text.contains("`-f compose.yaml` would be ignored"),
            "{text}"
        );
        assert!(
            text.contains("run it without them: ulak clean --prune"),
            "{text}"
        );
    }

    #[test]
    fn a_retirement_failure_is_reported_with_its_path() {
        let report = crate::intent::Retired {
            stacks: Vec::new(),
            failures: vec![crate::intent::Trouble {
                path: "/state/stacks/x/desired.json".into(),
                why: "permission denied".into(),
            }],
        };
        let text = ui::flatten(&no_failures(&report, "stale declaration(s)").unwrap_err());
        assert!(
            text.contains("1 stale declaration(s) could not be removed"),
            "{text}"
        );
        assert!(
            text.contains("/state/stacks/x/desired.json: permission denied"),
            "{text}"
        );
        assert!(no_failures(&crate::intent::Retired::default(), "x").is_ok());
    }

    #[test]
    fn every_root_command_named_in_docker_help_still_exists() {
        let help = crate::catalog::help(&[]).expect("the docker help tree to render");
        let line = help
            .lines()
            .find(|l| l.contains("own commands ("))
            .expect("the root-command sentence to still be printed");
        let open = line.find('(').expect("an opening parenthesis");
        let close = line.find(')').expect("a closing parenthesis");
        let mut named: Vec<String> = line[open + 1..close]
            .split(',')
            .map(|name| name.trim().to_string())
            .collect();
        named.sort();
        assert!(named.len() >= 4, "parsed nothing useful from: {line}");

        let mut real: Vec<String> = crate::cli::completion_command()
            .get_subcommands()
            .map(|c| c.get_name().to_string())
            .filter(|name| name != "docker" && name != "help")
            .collect();
        real.sort();
        assert_eq!(
            named, real,
            "`ulak docker --help` must name exactly the root commands that exist"
        );
    }

    // Cargo gives tests a pipe; spelled out so `--nocapture` cannot add escape codes.
    fn plain() -> ui::Style {
        ui::Style {
            dim: "",
            red: "",
            green: "",
            yellow: "",
            blue: "",
            bold: "",
            off: "",
        }
    }

    #[test]
    fn an_open_port_with_nobody_behind_it_is_listed_with_the_reason() {
        let mut t = crate::intent::TunnelState {
            port: 18083,
            service: "later".into(),
            open: true,
            service_running: Some(false),
            remote_port: None,
        };
        let line = tunnel_line(&t, &plain());
        assert!(line.starts_with("localhost:18083"), "{line}");
        assert!(
            line.contains("later") && line.contains("no container"),
            "{line}"
        );

        t.service_running = Some(true);
        assert!(!tunnel_line(&t, &plain()).contains("no container"));
        t.service_running = None;
        assert!(
            !tunnel_line(&t, &plain()).contains("no container"),
            "an older service's report does not know, and must not cry wolf"
        );
    }

    #[test]
    fn a_remapped_port_names_the_server_port_and_a_plain_one_is_unchanged() {
        let mut t = crate::intent::TunnelState {
            port: 5432,
            service: "db".into(),
            open: true,
            service_running: Some(true),
            remote_port: None,
        };
        assert_eq!(tunnel_line(&t, &plain()), "localhost:5432 → db");
        t.port = 15432;
        t.remote_port = Some(5432);
        assert_eq!(tunnel_line(&t, &plain()), "localhost:15432 → db:5432");
        t.service_running = Some(false);
        assert_eq!(
            tunnel_line(&t, &plain()),
            "localhost:15432 → db:5432   (no container is running for it)"
        );

        t.open = false;
        assert_eq!(
            blocked_line(&t),
            "15432 NOT tunneled (db:5432) — who holds it: lsof -i :15432"
        );
        t.remote_port = None;
        t.port = 5432;
        assert_eq!(
            blocked_line(&t),
            "5432 NOT tunneled (db) — who holds it: lsof -i :5432"
        );
    }

    #[test]
    fn status_lists_held_conflicts_and_says_nothing_without_them() {
        let plain = plain();
        assert!(conflict_lines(&[], &plain).is_empty());
        let two = ["src/a.rs".to_string(), "web/b.ts".to_string()];
        assert_eq!(
            conflict_lines(&two, &plain),
            [
                "conflicts src/a.rs   (both copies kept)",
                "          web/b.ts   (both copies kept)",
            ]
        );
        let many: Vec<String> = (0..13).map(|i| format!("f{i:02}")).collect();
        let lines = conflict_lines(&many, &plain);
        assert_eq!(lines.len(), LISTED_CONFLICTS + 1);
        assert_eq!(lines.last().map(String::as_str), Some("          +3 more"));

        let mut st = crate::intent::Status {
            connection: "up".into(),
            ..Default::default()
        };
        let quiet = fleet_detail(Some(&st), &plain);
        assert!(!quiet.contains("conflict"), "{quiet}");
        st.conflicts = two.to_vec();
        let line = fleet_detail(Some(&st), &plain);
        assert!(line.contains(" · 2 sync conflict(s)"), "{line}");
    }

    #[test]
    fn a_port_with_nobody_behind_it_is_not_counted_home() {
        let plain = plain();
        let tunnel = |port, open, service_running| crate::intent::TunnelState {
            port,
            service: "svc".into(),
            open,
            service_running,
            remote_port: None,
        };
        let st = crate::intent::Status {
            connection: "up".into(),
            tunnels: vec![
                tunnel(8080, true, Some(true)),
                tunnel(8081, true, None),
                tunnel(8082, true, Some(false)),
                tunnel(8083, false, Some(true)),
            ],
            ..Default::default()
        };
        let line = fleet_detail(Some(&st), &plain);
        assert!(
            line.contains("localhost:8080") && line.contains("localhost:8081"),
            "{line}"
        );
        assert!(
            !line.contains("localhost:8082"),
            "an unanswered port listed as home is the lie this exists to remove: {line}"
        );
        assert!(line.contains("1 port(s) with no container"), "{line}");
        assert!(line.contains("1 not tunneled"), "{line}");
    }

    #[test]
    fn the_state_roll_up_separates_never_started_from_stopped() {
        assert_eq!(
            summarize_states("running\nrunning\nexited\n"),
            Stack::Counts("3 container(s): 2 running, 1 exited".into())
        );
        assert_eq!(
            summarize_states("exited\ndead\ncreated\n"),
            Stack::Counts("3 container(s): 0 running, 2 exited, 1 in between".into())
        );
        assert_eq!(summarize_states("\n  \n"), Stack::Absent);
        assert_eq!(summarize_states("NO_ENGINE\n"), Stack::Unknown);
    }

    fn row(selector: &str, live: bool, files: Option<&str>, detail: &str) -> Row {
        Row {
            live,
            selector: selector.into(),
            destination: "devbox".into(),
            files: files.map(String::from),
            detail: detail.into(),
            full: None,
        }
    }

    #[test]
    fn stack_rows_put_live_first_and_line_up_their_columns() {
        let lines = stack_lines(
            vec![
                row("shop-test", false, Some("compose.test.yaml"), "idle detail"),
                row("shop", true, Some("compose.yaml"), "link up"),
            ],
            &plain(),
        );
        assert_eq!(
            lines,
            vec![
                " live  shop       devbox  compose.yaml       link up",
                " idle  shop-test  devbox  compose.test.yaml  idle detail",
            ]
        );
        let fleet = stack_lines(vec![row("a-long-name", true, None, "x")], &plain());
        assert_eq!(fleet, vec![" live  a-long-name  devbox  x"]);

        let mut full = row("shop", true, None, "x");
        full.full = Some("ulak -f /code/compose.yaml -p shop status".into());
        assert_eq!(
            stack_lines(vec![full], &plain()),
            vec![
                " live  shop  devbox  x",
                "       ulak -f /code/compose.yaml -p shop status",
            ]
        );
    }

    #[test]
    fn an_idle_row_says_since_when_and_promises_no_bare_command() {
        let mut desired = crate::intent::Desired {
            schema: crate::intent::SCHEMA,
            live: false,
            workspace_id: "abc".into(),
            workspace_namespace: "client-a".into(),
            destination: "devbox".into(),
            identity: "shop-test".into(),
            cwd: "/code/shop".into(),
            argv_globals: Vec::new(),
            compose_env: std::collections::BTreeMap::new(),
            updated_unix: crate::intent::now_unix() - 3 * 86_400,
        };
        let detail = row_detail(&desired, true, None, &plain());
        assert_eq!(detail, "not maintained · since 3d ago");
        desired.updated_unix = 0;
        assert_eq!(row_detail(&desired, true, None, &plain()), "not maintained");
        assert!(
            row_detail(&desired, false, None, &plain()).contains("compose file it named is gone")
        );
    }

    fn desired(identity: &str, live: bool) -> crate::intent::Desired {
        crate::intent::Desired {
            schema: crate::intent::SCHEMA,
            live,
            workspace_id: "abc".into(),
            workspace_namespace: "client-a".into(),
            destination: "devbox".into(),
            identity: identity.into(),
            cwd: "/code/shop".into(),
            argv_globals: Vec::new(),
            compose_env: std::collections::BTreeMap::new(),
            updated_unix: 1_700_000_000,
        }
    }

    fn reported() -> crate::intent::Status {
        let tunnel = |port, service: &str, remote_port, open, running| crate::intent::TunnelState {
            port,
            service: service.into(),
            open,
            service_running: running,
            remote_port,
        };
        crate::intent::Status {
            schema: crate::intent::SCHEMA,
            updated_unix: 1_700_000_100,
            connection: "up".into(),
            since_unix: 1_700_000_000,
            tunnels: vec![
                tunnel(18080, "web", Some(8080), true, Some(true)),
                tunnel(5432, "db", None, false, None),
                tunnel(6379, "cache", None, true, Some(false)),
            ],
            last_sync_unix: 1_700_000_050,
            pulled_total: 3,
            note: Some("2 file(s) are held as sync conflicts".into()),
            conflicts: vec!["src/b.rs".into(), "src/a.rs".into()],
            reverse: Vec::new(),
        }
    }

    #[test]
    fn a_live_stack_lists_its_tunnels_with_both_ports_and_its_conflicts() {
        let st = reported();
        let row = stack_json(
            "shop".into(),
            &desired("shop", true),
            true,
            Some(&st),
            Some(2),
            None,
        );
        assert_eq!(row.state, "up");
        let ports: Vec<(u32, u32, bool)> = row
            .tunnels
            .iter()
            .map(|t| (t.local_port, t.remote_port, t.open))
            .collect();
        assert_eq!(
            ports,
            vec![(5432, 5432, false), (6379, 6379, true), (18080, 8080, true)]
        );
        assert_eq!(row.conflicts, vec!["src/a.rs", "src/b.rs"]);
        assert_eq!(row.pending_deletions, Some(2));
        assert_eq!(row.last_sync_unix, Some(1_700_000_050));
        assert!(row.note.is_some());
    }

    #[test]
    fn an_idle_stack_announces_no_ports_and_a_lost_compose_file_says_so() {
        let st = reported();
        let idle = stack_json(
            "shop".into(),
            &desired("shop", false),
            true,
            Some(&st),
            Some(0),
            None,
        );
        assert_eq!(idle.state, "idle");
        assert!(idle.tunnels.is_empty() && idle.conflicts.is_empty() && idle.note.is_none());
        assert_eq!(idle.reported_unix, Some(1_700_000_100));

        let gone = stack_json(
            "shop".into(),
            &desired("shop", true),
            false,
            None,
            None,
            None,
        );
        assert_eq!(gone.state, "compose_missing");
        assert_eq!(gone.pending_deletions, None, "unknown is not zero");

        let silent = stack_json(
            "shop".into(),
            &desired("shop", true),
            true,
            None,
            Some(0),
            None,
        );
        assert_eq!(silent.state, "unreported");
        assert_eq!((silent.reported_unix, silent.last_sync_unix), (None, None));
    }

    #[test]
    fn extra_and_reverse_tunnels_say_which_end_listens() {
        let extra = crate::intent::TunnelState {
            port: 18080,
            service: String::new(),
            open: true,
            service_running: None,
            remote_port: Some(8080),
        };
        assert_eq!(
            tunnel_line(&extra, &plain()),
            "localhost:18080 → server:8080"
        );
        assert_eq!(
            blocked_line(&crate::intent::TunnelState {
                open: false,
                ..extra
            }),
            "18080 NOT tunneled (server:8080) — who holds it: lsof -i :18080"
        );
        let r = crate::intent::ReverseState {
            remote_port: 19003,
            local_port: 9003,
            open: true,
        };
        assert_eq!(reverse_line(&r, &plain()), "server:19003 → localhost:9003");
        let refused = reverse_refused_line(&r, "devbox");
        assert!(
            refused.starts_with("server:19003 NOT reverse-forwarded (→ localhost:9003)")
                && refused.ends_with("ssh devbox ss -ltnp 'sport = :19003'"),
            "{refused}"
        );
    }

    #[test]
    fn status_json_marks_extras_and_lists_reverse_tunnels_while_live() {
        let mut st = reported();
        st.tunnels.push(crate::intent::TunnelState {
            port: 9000,
            service: String::new(),
            open: true,
            service_running: None,
            remote_port: Some(9000),
        });
        st.reverse = vec![
            crate::intent::ReverseState {
                remote_port: 19003,
                local_port: 9003,
                open: false,
            },
            crate::intent::ReverseState {
                remote_port: 8000,
                local_port: 8000,
                open: true,
            },
        ];
        let row = stack_json(
            "shop".into(),
            &desired("shop", true),
            true,
            Some(&st),
            Some(0),
            None,
        );
        let json = serde_json::to_value(&row).unwrap();
        let tunnels = json["tunnels"].as_array().unwrap();
        let extra = tunnels
            .iter()
            .find(|t| t["local_port"] == 9000)
            .expect("the extra is listed");
        assert_eq!(extra["extra"], true);
        assert_eq!(extra["service"], "");
        assert_eq!(extra["service_running"], serde_json::Value::Null);
        assert!(
            tunnels
                .iter()
                .filter(|t| t["local_port"] != 9000)
                .all(|t| t.get("extra").is_none()),
            "a published port carries no extra key: {tunnels:?}"
        );
        assert_eq!(
            json["reverse"],
            serde_json::json!([
                {"remote_port": 8000, "local_port": 8000, "open": true},
                {"remote_port": 19003, "local_port": 9003, "open": false}
            ])
        );

        let idle = stack_json(
            "shop".into(),
            &desired("shop", false),
            true,
            Some(&st),
            Some(0),
            None,
        );
        let json = serde_json::to_value(&idle).unwrap();
        assert!(
            json.get("reverse").is_none(),
            "a stack nobody keeps live lists no reverse tunnels: {json}"
        );
    }

    #[test]
    fn the_status_json_shape_is_pinned() {
        let st = reported();
        let doc = StatusJson {
            scope: "machine",
            service: crate::agent::Report {
                state: "running",
                installed: true,
                running: true,
                auto: true,
                pid: Some(4242),
                version: Some("0.4.0".into()),
                summary: "running (pid 4242, v0.4.0)".into(),
                problem: None,
                next: None,
                agent: Some("/Users/x/Library/LaunchAgents/dev.ulak.plist".into()),
                log: Some("/Users/x/.local/state/ulak/service/service.log".into()),
                log_exists: true,
                stacks: None,
            },
            stacks: sorted(vec![
                stack_json(
                    "shop".into(),
                    &desired("shop", true),
                    true,
                    Some(&st),
                    Some(0),
                    None,
                ),
                stack_json(
                    "blog".into(),
                    &desired("blog", false),
                    true,
                    None,
                    Some(1),
                    None,
                ),
            ]),
            others_live: None,
            detail: None,
        };
        let json = ui::json_text(&doc).unwrap();
        assert!(!json.contains('\x1b'));
        insta::assert_snapshot!(json);
    }

    #[test]
    fn the_server_probe_reads_its_three_sections() {
        let text = "ULAK_WORKSPACE_OK\nNAME   IMAGE\nweb    nginx\n==ULAK:states==\nrunning\nexited\ncreated\n==ULAK:disk==\n/dev/sda1 100 50 20971520 50% /\n";
        let probe = Probe::parse(text);
        assert!(!probe.missing);
        assert_eq!(probe.ps, vec!["NAME   IMAGE", "web    nginx"]);
        assert_eq!(probe.disk_free_gb, Some(20));
        assert_eq!(
            Remote::of(&probe),
            Remote {
                workspace_exists: true,
                containers: Some(Containers {
                    total: 3,
                    running: 1,
                    exited: 1,
                    other: 1
                }),
                disk_free_gb: Some(20),
            }
        );

        let missing = Probe::parse("ULAK_WORKSPACE_MISSING\n==ULAK:states==\n==ULAK:disk==\n");
        assert!(missing.missing);
        assert_eq!(Remote::of(&missing).containers, None);
        let no_engine =
            Probe::parse("ULAK_WORKSPACE_OK\n==ULAK:states==\nNO_ENGINE\n==ULAK:disk==\n");
        assert_eq!(
            Remote::of(&no_engine).containers,
            None,
            "silence is not zero"
        );
        assert_eq!(count_states(""), Some(Containers::default()));
    }
}
