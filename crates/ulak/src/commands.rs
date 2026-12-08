//! The daily pair: status / clean. Each stays a thin composition of the
//! tested building blocks.
//!
//! `status --json` answers in the same three scopes from the same reads,
//! through pure builders (`stack_json`). It keeps the report's rule about
//! history: a stack nobody left up lists no tunnels.
//!
//! `dev` used to live here, and with it a `Babysat` machine that watched
//! background children for an unexpected death. Both are gone. The work
//! moved into the service, and the babysitting moved into the thing that
//! actually needed it: a tunnel child that owns its own connection
//! (`forward.rs`), where an exit means failure and nothing else.
//!
//! `shell` used to live here too. `shell <service>` was
//! `docker compose exec <svc> bash||sh` spelled a second way, and the
//! bare form was one ssh call into the workspace directory — neither is
//! Ulak's own capability, and the first was a second answer to a
//! question `ulak docker compose exec` already answers. Refusals that
//! need a session on the server name the host through `ulak status`
//! now, or hand over the `scp -r` that does the specific job.

use std::process::ExitCode;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::compose;
use crate::config::{self, Bound};
use crate::lockfile::WorkspaceLock;
use crate::ssh::sh_quote;
use crate::ui::{self, fail};

// ─── status ─────────────────────────────────────────────────────────

/// What this MACHINE is doing — every workspace at once, from local files
/// only.
///
/// The workspaces a user leaves up accumulate, and what was settled about
/// it is: not a TTL and not an `adopt` command, because
/// docker does not forget a stack either. The problem was never that
/// they pile up, it is that there was nowhere to SEE them piled. Every
/// number here is read from disk — no ssh, no docker, so it answers
/// instantly and works with the laptop shut off the network.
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
                // A compose file that is gone is a checkout that was deleted
                // or moved. Named rather than hidden, because the workspace
                // it left on a server is still taking up space there.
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
    // By name, from right here: "cd into it" named no directory, and a
    // checkout with two stacks answered the cd with a refusal.
    println!("\ndetails for one: ulak status <name>");
    finish_fleet(health)
}

/// Every stack declared in this directory, side by side.
///
/// Status used to refuse here and print each stack's full invocation.
/// But it asks nothing that needs ONE stack: "what is going on here?" has
/// an answer for all of them, read from local files like the fleet's, plus
/// the name that opens one in full.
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

/// One stack as the fleet and the directory view list it.
struct Row {
    live: bool,
    /// What `ulak status <name>` takes to open it.
    selector: String,
    destination: String,
    /// Its Compose files. Only the directory view shows them: there they
    /// are what tells apart two stacks of one checkout.
    files: Option<String>,
    detail: String,
    /// `--raw`: its whole invocation, on a line of its own below it.
    full: Option<String>,
}

/// The last column: what the service last saw for a live stack.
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
        // Not "ulak docker compose up -d starts it": that bare line starts
        // whatever Docker discovers, which in a checkout with two stacks is
        // at most one of them. `ulak status <name>` spells the exact one.
        (true, false) => match desired.updated_unix {
            0 => format!("{}not maintained{}", s.dim, s.off),
            at => format!("{}not maintained · since {}{}", s.dim, ago(at), s.off),
        },
        (true, true) => fleet_detail(status, s),
    }
}

/// Print the count line and the rows.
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

/// The rows, live first and then by name, in aligned columns. Built apart
/// from the printing so the layout has a test.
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
            // Under the name column, so the row still reads first.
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
    // A real stack publishes a lot — measured, one workspace held 21 open
    // ports. Printing them all turns one row into an unreadable line and
    // buries the twenty other workspaces under it, so the fleet view counts
    // and the per-project `status` lists.
    //
    // A port that is open with no container behind it is NOT "home":
    // home means a connect reaches the service, and this one accepts and
    // then dies. It is not "not tunneled" either — the port is bound and
    // safe — so it is its own count. `None` counts as home: an older
    // service's file simply does not know, and crying wolf over every
    // port of a mixed-version machine would be worse than the gap.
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

/// How many conflicted files `status` lists before it counts the rest.
const LISTED_CONFLICTS: usize = 10;

/// The `conflicts` rows of `status`: every held file up to a bound, under
/// one label, so the note's "a.rs, b.rs and 4 more" has its full answer
/// one line down. Nothing at all when nothing is held.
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

/// One open tunnel as `status` lists it. A function rather than the
/// `println!` itself so the THIRD state has a test: the port is bound
/// (deliberately, from the moment the stack was declared) but no
/// container answers behind it — a connect succeeds and then dies. Said
/// here, where the expectation is created, because the `compose ps` a
/// few lines down shows that service missing and one screen must not
/// contradict itself. `None` is an older service's report and renders
/// as it always did. A port `[forward] remap` moved names the server's
/// port after the service, the one number the local side no longer says;
/// a `[forward] extra` port, which no service owns, reads `server:<port>`
/// (`intent::forward_target`).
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

/// One port that could not be taken, as `status` warns about it: the
/// LOCAL number is what `lsof` must be asked about, and a remapped one
/// also names the server port it was meant to reach.
fn blocked_line(t: &crate::intent::TunnelState) -> String {
    format!(
        "{} NOT tunneled ({}) — who holds it: lsof -i :{}",
        t.port,
        crate::intent::forward_target(&t.service, t.remote_port),
        t.port
    )
}

/// One `[forward] reverse` tunnel as `status` lists it: the server's port
/// first, because that is the one something on the server connects to.
fn reverse_line(r: &crate::intent::ReverseState, s: &ui::Style) -> String {
    format!(
        "server:{} {}→{} localhost:{}",
        r.remote_port, s.dim, s.off, r.local_port
    )
}

/// A reverse tunnel the server refused or dropped. The holder, if any, is
/// on the SERVER, so that is where the question is asked.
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
    // Typed anywhere else, this is not a mistake to correct. The answer
    // to "these workspaces pile up" is not a TTL, it is being able to SEE
    // them — and seeing them must not need a new
    // command, because the question is the same one: what is going on?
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
    // The name `ulak status <name>` takes leads, rather than the workspace
    // directory's name: one checkout can hold several stacks, and naming
    // the directory made `ulak status shop-test` answer "project shop".
    let identity = project.compose_identity();
    println!("{}stack{}     {identity}", s.bold, s.off);
    println!(
        "{}local{}     {}",
        s.bold,
        s.off,
        project.inv.project_dir.display()
    );
    // The captured invocation is shown, not implied: a `-p` or `-f` set
    // must never steer a command invisibly.
    println!("{}compose{}   {}", s.bold, s.off, project.inv.flags_line());
    if project.anchor != project.inv.project_dir {
        println!("{}anchor{}    {}", s.bold, s.off, project.anchor.display());
    }
    // What actually travels — the answer the prototype could not give,
    // because it sent a tree and hoped.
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

    // Local truth, before a single byte goes over the wire: what did you
    // ASK for, and what has the background actually managed? Everything
    // above this line describes a workspace; these two lines are the first
    // that describe its life.
    let id = crate::intent::stack_id(&dest, &identity);
    let live = crate::intent::read_desired(&id);
    // Rendered from the pinned project, so when the config has moved on the
    // lines carry the declared server — see `management::render_project`.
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
        // A workspace nobody left up is not being maintained, so the last
        // thing the service saw is HISTORY. Presenting it as current is
        // how this command ends up announcing a port that closed hours
        // ago — measured here: four hours after `down`, status still
        // read "link up · localhost:5434" while nothing listened there,
        // which is precisely the failure class the product exists to
        // remove, committed by the product.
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
            // The addresses themselves, not a count. "2/3 tunnel(s)" told
            // you that something was reachable without telling you WHERE,
            // which is the one thing a port forward exists to answer —
            // and it is the first question a user actually asked of this
            // command.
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
    // The other half of that same answer: a stack you left up in another
    // Compose project is still being maintained, still holding local ports, and
    // until now there was nowhere that said so.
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
    let pending = crate::invocation::pending_deletions(&project.state_key(&dest));
    if pending > 0 {
        println!();
        ui::warn(&format!(
            "{pending} file(s) the project no longer has are still on the server"
        ));
        let budget = format!("--max-delete={pending}");
        let sync = crate::management::root_command(&project, &["sync", &budget]);
        ui::dim(&format!("clear them: {sync}"));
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

// ─── status --json ──────────────────────────────────────────────────

/// `ulak status --json`: the same three scopes as the report, as data.
/// Everything but `detail.remote` is read from local files, like the
/// report; one stack also takes the report's one round trip. Keys are
/// sorted by `ui::print_json`, lists here.
#[derive(Debug, Serialize)]
struct StatusJson {
    /// `machine` (outside a project), `directory` (several stacks
    /// declared here) or `stack` (one).
    scope: &'static str,
    service: crate::agent::Report,
    /// Sorted by name, then server.
    stacks: Vec<StackJson>,
    /// Other live stacks on this machine; absent in the machine scope,
    /// whose `stacks` are all of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    others_live: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<Detail>,
}

/// One stack, as every scope lists it.
#[derive(Debug, PartialEq, Serialize)]
struct StackJson {
    /// What `ulak status <name>` takes.
    name: String,
    identity: String,
    destination: String,
    live: bool,
    /// `idle`, `compose_missing`, `unreported`, or the service's last
    /// link word: `up`, `down`, `blocked`.
    state: String,
    /// Its Compose files, in the directory scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    files: Option<String>,
    /// When it was last declared up or down.
    declared_unix: u64,
    /// When the service last reported on it; null when it never has.
    reported_unix: Option<u64>,
    last_sync_unix: Option<u64>,
    pulled_total: u64,
    /// Only while live: a stopped stack's last report is history, and
    /// listing its ports would announce ports nobody holds.
    tunnels: Vec<TunnelJson>,
    /// `[forward] reverse` tunnels, only while live like `tunnels`;
    /// absent when there are none, so a stack without them reads as before.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    reverse: Vec<ReverseJson>,
    conflicts: Vec<String>,
    note: Option<String>,
    /// Files the project no longer has that are still on the server;
    /// null when its declaration no longer rebuilds.
    pending_deletions: Option<usize>,
}

#[derive(Debug, PartialEq, Serialize)]
struct TunnelJson {
    local_port: u32,
    /// The server's published port; differs from `local_port` only when
    /// `[forward] remap` moved it.
    remote_port: u32,
    /// Empty for a `[forward] extra` port, which no Compose service owns.
    service: String,
    /// True for a `[forward] extra` port; absent otherwise.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    extra: bool,
    /// False: the local port is held by something else.
    open: bool,
    /// Whether a container was running behind it at the last probe;
    /// null from a service too old to say, and for an extra port.
    service_running: Option<bool>,
}

#[derive(Debug, PartialEq, Serialize)]
struct ReverseJson {
    /// The port the server's loopback listens on.
    remote_port: u32,
    /// The port on this machine's loopback it reaches.
    local_port: u32,
    /// False: the server refused it, or the ssh holding it ended.
    open: bool,
}

/// One stack's row, apart from every read. The same rules as the
/// report's `row_detail` and `fleet_detail`.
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

/// The one stack's workspace, as the report's header lines show it.
#[derive(Debug, Serialize)]
struct Detail {
    local: String,
    compose: String,
    /// Only when it differs from `local`.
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
    /// Null when the engine did not answer; all zero when nothing
    /// carries the project's label.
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
    // Never declared: described as the idle stack it would be, so the
    // shape does not change with history.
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

/// A wall-clock age in words. `SystemTime` on purpose: this measures how
/// long ago something happened in the world, which is exactly the thing
/// `Instant` cannot see across a laptop sleep.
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

/// What the engine's own `.State` words add up to.
#[derive(Debug, PartialEq)]
enum Stack {
    /// The roll-up line.
    Counts(String),
    /// Nothing carries this project's label. That is NOT "0 running" —
    /// it means the stack has never existed on this server, or was taken
    /// down — and it deserves its own sentence.
    Absent,
    /// The engine did not answer. `compose ps` has already printed the
    /// real problem right above; a roll-up would only add noise.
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

/// The engine's `.State` words, counted. `None` when the engine did not
/// answer — not zero containers, which is `Stack::Absent`'s sentence.
fn count_states(states: &str) -> Option<Containers> {
    if states.contains("NO_ENGINE") {
        return None;
    }
    let mut c = Containers::default();
    for word in states.split_whitespace() {
        match word {
            "running" => c.running += 1,
            "exited" | "dead" => c.exited += 1,
            _ => c.other += 1, // created, restarting, paused, removing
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
    /// Created, restarting, paused, removing: "in between".
    other: usize,
}

/// What one round trip to the server says about one stack: the
/// workspace, `compose ps -a`, the containers' states and free disk.
#[derive(Debug, PartialEq)]
struct Probe {
    missing: bool,
    /// `compose ps -a` as the server printed it.
    ps: Vec<String>,
    states: String,
    disk_free_gb: Option<u64>,
}

impl Probe {
    /// `ps` without -a shows RUNNING containers only, so a stopped stack
    /// printed nothing but a column header (73 bytes, exit 0) and "never
    /// started", "shut down cleanly" and "crashed 43 hours ago" all
    /// looked identical. `-a` shows them; the state roll-up underneath
    /// answers the question at a glance. Both travel in ONE round trip,
    /// and the count comes from the engine's own label filter so it needs
    /// no compose model at all.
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

// ─── clean ──────────────────────────────────────────────────────────

/// What `ulak clean` was asked to do. clap has already refused the
/// combinations that contradict each other (`cli.rs`).
pub struct CleanArgs<'a> {
    pub stack: Option<&'a str>,
    pub forget: Option<&'a str>,
    /// With `forget`: every checkout on this machine, not only this one.
    pub all: bool,
    /// Declarations whose checkout is gone from this machine.
    pub prune: bool,
    /// The answer to `all`'s and `prune`'s question, given up front.
    pub yes: bool,
}

/// `clean` removes the remote workspace; `--forget-destination` removes
/// this checkout's memory that it ever declared a stack on one server, and
/// `--all` every checkout's; `--prune` removes the declarations whose
/// checkout is gone. The split is the point: the first needs the server,
/// the others exist precisely because a server or a checkout is gone.
pub fn clean(globals: &[String], args: &CleanArgs<'_>) -> Result<ExitCode> {
    match (args.forget, args.prune) {
        (Some(destination), _) if args.all => forget_everywhere(globals, destination, args.yes),
        (Some(destination), _) => forget_destination(globals, destination),
        (None, true) => prune(globals, args.yes),
        (None, false) => clean_remote(globals, args.stack),
    }
}

/// Retire what this checkout declared on a server that no longer exists.
///
/// Reaches for nothing: no `Ssh`, no `management::project` (which would
/// select by today's config and re-derive a destination the flag already
/// named), no Docker labels, no protect prompt. Everything it can refuse it
/// refuses from local files, and the source-pinning test below keeps it so.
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
    // Trimmed, not validated: the value is only ever COMPARED against
    // destinations that were validated when their declaration was rebuilt.
    // A value that matches nothing cannot report a false success —
    // `declared_on` refuses and names what was declared — and the config
    // validator would answer a typo by offering to edit a TOML file the
    // value never came from.
    let destination = destination.trim();
    let workspaces = crate::management::declared_on(destination)?;
    // The human waits for the locks: a concurrent `up` on this checkout may
    // be re-declaring the very stack this retires, and one of the two would
    // otherwise lose silently. Every matching workspace is held before the
    // first removal, in `declared_on`'s sorted order, so two overlapping
    // forgets cannot wait on each other.
    let _locks = workspaces
        .iter()
        .map(|id| WorkspaceLock::acquire(id))
        .collect::<Result<Vec<_>>>()?;

    // Declarations FIRST. They are the entire wedge — management selection,
    // the service worker and `Fleet::reload` all read `desired.json` — and
    // they are the only removal here with no data-safety consequence, since
    // a declaration describes intent and never bytes. A failure below still
    // leaves the user unwedged.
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
    // A cached model for that server is only a cache: safe to drop, and
    // wrong to keep once nothing will ever be resolved against it again.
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

/// What the retirement prints. Built here and printed by the caller: the
/// words are the deliverable, and cargo gives tests a pipe, not a tty.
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
    // Aimed: with the declaration gone, nothing pins that server any more,
    // and a bare `ulak clean` would select by today's config and remove the
    // REPLACEMENT server's workspace.
    lines.push(format!(
        "this checkout still remembers what it sent to {destination}; if that server ever answers again, remove those files properly with: {}",
        crate::management::aimed_at(destination, "ulak clean")
    ));
    lines
}

// ─── offline sweeps ─────────────────────────────────────────────────
//
// `--forget-destination <HOST> --all` and `--prune` act on every checkout
// on this machine, including ones that no longer exist, so they list what
// they will retire and ask first; `--yes` is the answer for a teardown
// script. They contact no server — the source-pinning test below holds
// them to that as it holds `forget_destination` — and they retire through
// `intent::retire_where`, which leaves every receipt under `workspaces/`.
// Locks are taken after the answer, never across a prompt, and the
// retirement re-reads each declaration under them: only one that is still
// exactly what was listed goes (`as_listed`), because the answer may have
// taken minutes and `up` declares before it takes the workspace lock.

/// Retire one dead server's declarations from every checkout on this
/// machine, deleted worktrees included.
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
    // Exactly what was listed, unchanged: a stack declared on this server
    // while the question waited — even from a listed checkout, whose lock
    // is held here — is an `up` in progress, not something the user was
    // shown.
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

/// Retire the declarations whose checkout or Compose file is gone.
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
    // Exactly what was listed, unchanged, and still gone: a worktree
    // recreated at that path, or a stack declared again, after the answer
    // is not what the user agreed to retire.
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

/// Compose globals select by file; these select by server or by absence.
/// Silently ignoring `-f` would let a user believe they had scoped it.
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

/// `--yes`, or a yes at a terminal. `ui::confirm` answers no without one,
/// so a script that forgot `--yes` stops here having changed nothing.
fn agreed(yes: bool, question: &str, retry: &str) -> Result<()> {
    agreed_with(yes, || ui::confirm(question), retry)
}

/// `agreed` with the question handed in, so tests never meet a terminal.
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

/// What a sweep listed before it asked, by stack id.
type Listed<'a> = std::collections::BTreeMap<&'a str, &'a crate::intent::Desired>;

/// Whether a declaration read under the locks is one the user was shown,
/// field for field. Both sweeps select through this, so neither retires a
/// stack declared, or declared again, while the question waited.
fn as_listed(listed: &Listed<'_>, stack_id: &str, desired: &crate::intent::Desired) -> bool {
    listed.get(stack_id).is_some_and(|was| *was == desired)
}

/// `no_failures`, after saying what DID go. A sweep that fails on its
/// third declaration has still retired two, and the service has already
/// stopped keeping them: the error alone would leave that unreported, and
/// for a live stack would drop the only line that says how to stop it.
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

/// What a sweep had already retired when it failed; empty when nothing
/// was. Never the success headline: the claim it makes is not true yet.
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

/// Declarations are the whole wedge; one that could not be removed is
/// named, never folded into a success.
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

/// What `--forget-destination <HOST> --all` is about to retire.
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

/// `remaining` is what is still declared on that server once the listed
/// declarations went: one made while the question waited. "Declared
/// nowhere" is said only when that is what the catalog now shows.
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
    // Aimed for the reason `forget_receipt` gives: nothing pins that server
    // any more, and a bare `ulak clean` would clean the replacement.
    lines.push(format!(
        "each checkout still remembers what it sent to {destination}; if that server ever answers again, remove those files properly from each one with: {}",
        crate::management::aimed_at(destination, "ulak clean")
    ));
    lines
}

/// What `--prune` is about to retire, and why each one.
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
    // Cleaning asks who owns an already-transported directory, not what
    // today's Compose model says. Going through `config::bind` here made
    // a syntax error in compose.yaml prevent the very cleanup that could
    // safely remove its old workspace. The invocation fixes the local
    // workspace id; intent and Docker's labels below decide whether it is
    // still in use. No resolved model or project identity participates.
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

    // A sync workspace can serve several Docker stacks (`-p a`, `-p b`),
    // on this destination. Removing its bytes because the CURRENT identity
    // happens to be down would leave another one running over a vanished
    // tree. A different destination has a different remote filesystem and
    // destination-specific receipts, so it neither vetoes this clean nor
    // loses its ledger. The declaration is pinned at `up`, so this remains
    // answerable even after the compose file changes or stops parsing.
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
        // Both pastes come from pinned projects, so `render_project` aims
        // them at the declared server when the config has moved — which is
        // the trap that closed the loop on the user who reported this: the
        // declared server was gone, `down` re-bound to its replacement and
        // addressed a stack that did not exist there. The hand-spelled
        // fallback has no project to carry the pin, so it is aimed here.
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

    // Local intent is the service contract; Docker's own labels are the
    // independent data-safety check. Created and stopped containers
    // count too: they still retain bind mounts into the workspace and
    // can be started again without another Compose invocation. Reading
    // every Compose container catches an explicit `-p` stack even if
    // local state was reset, without inventing a second Ulak ledger on
    // the server.
    //
    // How the labels are asked for is `compose::label_format`'s decision,
    // including why `{{.Labels}}` cannot be used and why it must stay one
    // `docker ps` round.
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
    // Spelled from the layout the server holds, which no model was
    // resolved here to say: the one this machine last recorded.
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

    // Containers may have written ROOT-owned files into bind mounts
    // (measured on the non-root fixture): when plain rm fails, a
    // throwaway busybox container deletes as root — docker access is
    // root-equivalent on the server anyway, and it stays a visible argv.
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

    /// The receipt is the only thing that tells a user what an offline
    /// retirement did and, above all, what it did NOT do: the server was
    /// never contacted, so nothing there changed. A user who reads it as
    /// "the workspace is gone from that machine" leaves a stale copy behind
    /// believing they cleaned up.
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

    /// An idle declaration costs the user nothing when it goes, and saying
    /// "the service stops keeping it" about one would be false.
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

    /// The whole promise of `--forget-destination` is that it works when
    /// the server does not. One `?` on anything that reaches the network
    /// would put the escape behind the very failure it exists to escape,
    /// and a green suite cannot show that — the scenario needs a destroyed
    /// server. So the function's source is read back instead.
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

    /// The machine-wide sweeps make the same promise as the per-checkout
    /// forget, from every directory and for checkouts that no longer exist:
    /// they work when the server does not. Read back the same way.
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

    /// Before asking, the machine-wide forget lists every declaration it
    /// will retire with the checkout it came from — a deleted worktree's
    /// marked as such — and says the server will not be contacted.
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

    /// The receipt names each checkout a stack came from, and the way back
    /// is aimed at the retired server so it never cleans its replacement.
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

        // A stack declared while the question waited was not retired, so
        // the server is still declared: the receipt counts what went and
        // hands back the command that lists the rest.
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

    /// Under the locks a sweep retires only what it listed, field for
    /// field. `up` declares before it takes the workspace lock, so a stack
    /// declared from a LISTED checkout while the question waited shares
    /// that checkout's workspace and server and must still be refused.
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

    /// The source half of the same rule: both sweeps hand `retire_where` a
    /// selector that goes through `as_listed`, and the machine-wide forget
    /// no longer selects by server and workspace alone.
    #[test]
    fn both_sweeps_select_through_the_listed_check() {
        let src = include_str!("commands.rs");
        for (name, next) in [
            (
                "fn forget_everywhere(",
                "\n/// Retire the declarations whose",
            ),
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

    /// A sweep that fails part-way says what it had already retired — with
    /// a live stack's way to stop it — and never as a success.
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

    /// Prune says which path went for each declaration, flags the live
    /// ones, and promises no server contact before asking; its receipt
    /// hands a live stack's owner the command that stops it on the server.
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

    /// Without `--yes` the question decides, and a no — which is what
    /// `ui::confirm` answers without a terminal — retires nothing and hands
    /// back the command that says yes up front.
    #[test]
    fn a_sweep_needs_yes_up_front_or_at_the_prompt() {
        assert!(agreed_with(true, || panic!("--yes must not ask"), "x").is_ok());
        assert!(agreed_with(false, || Ok(true), "x").is_ok());
        let refused = agreed_with(false, || Ok(false), "ulak clean --prune --yes").unwrap_err();
        let text = ui::flatten(&refused);
        assert!(text.contains("nothing was retired"), "{text}");
        assert!(text.contains("ulak clean --prune --yes"), "{text}");
    }

    /// Compose globals select by file; the sweeps never read one, so a
    /// `-f` beside them is refused with the command that works.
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

    /// A declaration that could not be removed is named, never folded into
    /// a success.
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

    /// `ulak docker --help` ends by pointing at Ulak's own root commands,
    /// and it kept naming `shell` for as long as `shell` had not existed.
    /// A sentence in a help screen is a promise; this reads it back.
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

        // Both directions: a name the sentence invents fails, and so does a
        // root command the sentence forgot. `docker` is the tree the reader
        // is already inside, and `help` is clap's own.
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

    /// The fleet's "home" count is a promise that a connect reaches the
    /// service. A tunnel that is open with no container behind it
    /// accepts the connect and then dies, so counting it as home is the
    /// exact lie `ulak status` printed on a real server — while an older
    /// service's report, which does not carry the answer at all, must
    /// keep counting as it always did rather than alarm a whole machine
    /// over a version skew.
    /// Cargo gives tests a pipe, so this is what `style_stdout()` would
    /// answer — spelled out so a `--nocapture` run cannot turn it into
    /// escape codes and fail the string assertions below.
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

    /// The line a user reads for each open port. Measured on a real
    /// server before the fix: a never-started service's port was listed
    /// exactly like a running one, and the user went to debug a
    /// server-side service that had never been brought up.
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

    /// A remapped port says the server's number after the service; a
    /// plain one reads exactly as it always did.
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

    /// Held files are listed by name under one label and bounded; the
    /// fleet row counts them. With none held neither says a word, so a
    /// healthy stack reads exactly as it did.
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
                tunnel(8081, true, None), // an older service: not known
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
        // The measured hole: with `ps` (no -a) a stopped stack printed a
        // bare column header and exit 0, so "never came up" and
        // "crashed 43 hours ago" were the same output.
        assert_eq!(
            summarize_states("running\nrunning\nexited\n"),
            Stack::Counts("3 container(s): 2 running, 1 exited".into())
        );
        assert_eq!(
            summarize_states("exited\ndead\ncreated\n"),
            Stack::Counts("3 container(s): 0 running, 2 exited, 1 in between".into())
        );
        // Nothing under the label at all is NOT "0 running" — it is a
        // stack that has never existed here, and it gets its own line.
        assert_eq!(summarize_states("\n  \n"), Stack::Absent);
        // A broken engine must not be reported as an empty stack: the
        // compose error printed above is the real news.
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

    /// Live first, then by name, with every column starting at the same
    /// place however long the names are. The directory view has a files
    /// column because there it is what tells two stacks of one checkout
    /// apart; the fleet has none.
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

        // `--raw` puts each whole invocation under its own row.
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

    /// An idle row never claims that a bare `up -d` starts it: in a
    /// checkout with two stacks that line starts whichever one Docker
    /// discovers.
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

    /// A live stack's report travels whole: every tunnel with both of its
    /// port numbers, sorted, and its conflicts sorted.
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

    /// The report's rule for history, kept in the JSON: a stopped stack
    /// announces no port, conflict or note, only when it was last seen.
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

    /// An extra port reads `server:<port>`, owned by no service; a reverse
    /// tunnel reads server first, and a refused one is asked about on the
    /// server, where its holder would be.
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

    /// `--json` marks an extra and lists reverse tunnels sorted by server
    /// port, only while the stack is live; a stack with neither keeps the
    /// pinned shape below, keys and all.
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

    /// The whole machine-scope document: keys sorted, stacks by name, no
    /// escape codes. Generated, never hand-written.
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

    /// One round trip's answer, read apart: the workspace marker, compose's
    /// own table, the engine's states and the free space.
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
