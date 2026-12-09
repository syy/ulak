//! The service: close the lid, open it in the morning, keep working.
//!
//! Four complaints, one structural hole: nothing in ulak owned a
//! long-lived job, so nobody created the tunnels, nobody could kill
//! them, and nobody noticed when they died. This module is the owner.
//!
//! **One process, one loop, and a main thread that never touches the
//! network.** Its only blocking point is `recv_timeout(TICK)`. That
//! single invariant is what makes the class launchd cannot see —
//! "running, and wedged forever" — impossible to construct here: every
//! byte that crosses the wire crosses it inside a worker, behind a
//! deadline, and the loop that decides what happens next is never the
//! thread waiting for it.
//!
//! **A polite stop closes what it opened.** SIGTERM and SIGINT arrive as
//! one more message on that channel (`stop_on_signals`); the loop ends,
//! every worker is hung up on and briefly waited for, and a worker that
//! ends drops its stacks, which closes their tunnels. Only SIGKILL still
//! leaves a tunnel behind, for the next start's `forward::sweep_orphans`.
//! The exit is still the signal's (`128 + n`), never 0: the agent's unit
//! revives every exit but a clean one (agent.rs), and a service someone
//! killed by hand was not told to stay off.
//!
//! **One worker per destination.** Everything that reaches a server —
//! probe, rsync, reconcile — serializes in that server's worker. That
//! preserves the invariant `ssh -O exit` needs: no second job is in
//! flight on the master we are about to retire.
//!
//! **One engine.** `sync.rs` owns both full reconciliation and its warm
//! session selection. The service passes file paths rather than inventing
//! another interpretation of ignores, ownership or deletion. Queued
//! watcher notices are coalesced before choosing the next reconcile; each
//! dirty bit stays set until the workspace lock is actually acquired.
//! Watch pruning includes normalized protect roots as well as walk excludes:
//! protected entries are intentionally absent from the walk's exclude list.
//!
//! **An edited `[sync]` reaches a running stack.** The fleet stamps each
//! job's configuration layers on every catalog read and rebuilds a job
//! whose layers changed — only once the change has stood still for a
//! whole read, so a half-written file is never acted on — then asks the
//! worker for a full reconcile under the new rules. A layer that no
//! longer loads leaves the running job, and the rules it had, in place.
//!
//! **The clock is the only sensor.** Suspend, a wifi handover, a VPN
//! drop and a server reboot are the same event — the connection is
//! gone — and `SystemTime` is the only thing that sees all four.
//! `Instant` on macOS is `CLOCK_UPTIME_RAW`: measured, it saw **0
//! seconds of a 41-hour sleep**. So the wake signal is a wall-clock
//! jump, and its answer is not "check whether the link survived" but
//! "assume it did not". Nothing in the chain waits out a keepalive's
//! 60 seconds or the OS's 75-second connect timeout.
//!
//! **A stack that is down is left alone.** No push, no pull, no tunnel,
//! just a sparse unmultiplexed probe. The old idle tick cost 1.14 MB and
//! ~2.9 s a round whether or not anything was running — about 1.6 GB a
//! night for a stack nobody had started.
//!
//! **A project label is not workspace ownership.** Two clients can address
//! the same Docker project name while their transported workspaces remain
//! separate. Every live container's Compose config/working-directory labels
//! must point into the job's workspace before the service syncs it or keeps
//! its tunnels. The manifest proves who owns a directory; Docker's labels
//! prove which directory the running stack actually uses. Both are required.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use notify_debouncer_full::notify::RecursiveMode;
use notify_debouncer_full::{DebounceEventResult, new_debouncer};

use crate::config::{self, Project, ReversePort};
use crate::footprint::{self, Footprint};
use crate::forward::{self, Reverses, Tunnels};
use crate::intent::{self, Status};
use crate::lockfile::WorkspaceLock;
use crate::ssh::{Ssh, sh_quote};
use crate::sync;
use crate::ui;

const TICK: Duration = Duration::from_secs(1);

const CATALOG_EVERY: Duration = Duration::from_secs(5);

const DEBOUNCE: Duration = Duration::from_millis(50);

const HARD_WAKE: Duration = Duration::from_secs(90);
const SOFT_WAKE: Duration = Duration::from_secs(5);

const BACKOFF: &[u64] = &[2, 5, 15, 30, 60, 120];
const BLOCKED_EVERY: Duration = Duration::from_secs(300);

const PROBE_EVERY: Duration = Duration::from_secs(15);
const SILENT_PROBE_EVERY: Duration = Duration::from_secs(120);
const IDLE_RECONCILE: Duration = Duration::from_secs(60);
const LOCK_HELD_RETRY: Duration = Duration::from_secs(1);
const RESOLVE_FAILED_RETRY: Duration = Duration::from_secs(15);
/// How long a stopping service waits for its workers to end and close
/// their tunnels. launchd sends SIGKILL five seconds after SIGTERM, and
/// the fallback for a worker still busy (`forward::sweep_orphans`) needs
/// the rest: a `ps` and a `kill` per recorded tunnel.
const STOP_GRACE: Duration = Duration::from_secs(3);

const AUDIT: &str = "service";

pub const STACK_DOWN: &str = "the stack is not running on";

pub fn run(foreground: bool) -> Result<ExitCode> {
    if !foreground && !config::machine_config().service.auto {
        ui::info("[service] auto = false — Ulak runs nothing in the background on this machine");
        ui::dim("run it by hand whenever you want it: ulak service run --foreground");
        return Ok(ExitCode::SUCCESS);
    }

    let Some(_service_lock) = crate::lockfile::ServiceLock::try_acquire()? else {
        ui::info("another Ulak service is already running on this machine — leaving it in charge");
        return Ok(ExitCode::SUCCESS);
    };
    crate::audit::set_context(AUDIT);

    // launchd sends SIGKILL five seconds after asking, so kill-on-drop can leave tunnels behind.
    let swept = forward::sweep_orphans();
    if swept > 0 {
        ui::warn(&format!(
            "closed {swept} tunnel(s) a previous service left behind"
        ));
    }

    let (tx, rx) = channel::<Signal>();
    let files = tx.clone();
    let mut debouncer = new_debouncer(DEBOUNCE, None, move |res: DebounceEventResult| {
        let _ = files.send(Signal::Files(res));
    })?;
    stop_on_signals(tx.clone())?;

    let mut fleet = Fleet::new(tx);
    let mut next_catalog = Instant::now();
    let mut last_seen = SystemTime::now();
    // Beat only from this thread: it never touches the network, so a stale beat means wedged.
    let started = intent::now_unix();
    let build = crate::agent::own_build();
    crate::agent::beat(started, &build);
    let mut next_beat = Instant::now() + crate::agent::BEAT_EVERY;
    ui::info("Ulak service — looking after every stack you left up   (Ctrl-C stops it)");

    let stopped_by = loop {
        match rx.recv_timeout(TICK) {
            Ok(Signal::Files(result)) => fleet.on_files(result),
            Ok(Signal::Watch {
                stack,
                dirs,
                excluded,
            }) => fleet.on_watch(&mut debouncer, stack, dirs, excluded),
            Ok(Signal::Stop(number)) => {
                ui::info(&format!(
                    "Ulak service — {}: closing tunnels and stopping",
                    signal_name(number)
                ));
                break number;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(crate::ui::fail!("the file watcher stopped unexpectedly")
                    .now("restart the service: ulak service run --foreground")
                    .into_err());
            }
        }

        if let Some(hard) = woke(&mut last_seen) {
            fleet.wake(hard);
        }

        if Instant::now() >= next_catalog {
            next_catalog = Instant::now() + CATALOG_EVERY;
            fleet.reload(&mut debouncer);
        }
        if Instant::now() >= next_beat {
            next_beat = Instant::now() + crate::agent::BEAT_EVERY;
            crate::agent::beat(started, &build);
        }
        fleet.keep_workers_alive();
    };

    // A worker owns its tunnels, so they close when IT ends, not when this
    // function returns: a process that exits under a live worker thread
    // runs none of that thread's destructors. One inside a step — a
    // transfer, or a probe of a server that does not answer — is not
    // waited out past the grace; what it still holds is closed by the pid
    // record, exactly as the next start's sweep would.
    let busy = fleet.stop(STOP_GRACE);
    if busy > 0 {
        let swept = forward::sweep_orphans();
        ui::warn(&format!(
            "{busy} destination(s) had not finished their current step after {}s — stopped anyway, closing {swept} tunnel(s) they held",
            STOP_GRACE.as_secs()
        ));
    }
    Ok(signal_exit(stopped_by))
}

/// The exit of a service a signal stopped: the shell's `128 + n`, as if
/// the signal had ended it. Never 0 — the agent's unit reads a clean exit
/// as "you were told not to run" and leaves the service dead (agent.rs),
/// which is `[service] auto = false`'s answer and not a `kill`'s. Before
/// the signal was caught, launchd revived a killed service; it still must.
fn signal_exit(number: i32) -> ExitCode {
    ExitCode::from(u8::try_from(128 + number).unwrap_or(1))
}

fn signal_name(number: i32) -> &'static str {
    if number == signal_hook::consts::SIGINT {
        "SIGINT"
    } else {
        "SIGTERM"
    }
}

/// SIGTERM and SIGINT become one more message on the loop's own channel.
///
/// Measured against a real server: `kill <pid>` of a foreground service
/// left its `ssh -N -L` child running under pid 1, still holding the
/// local port and still forwarding, until the next service start swept
/// it. Nothing was registered, so the default action ended the process
/// with no destructor run. (Ctrl-C at a terminal hid this: the terminal
/// signals the whole foreground group, ssh included.)
///
/// A message and not a flag, so the loop wakes at once instead of at its
/// next tick: launchd allows five seconds between SIGTERM and SIGKILL,
/// and the workers get most of it (`STOP_GRACE`). SIGHUP is deliberately
/// left alone — `nohup ulak service run --foreground` must keep meaning
/// what it says.
fn stop_on_signals(loop_tx: Sender<Signal>) -> Result<()> {
    use signal_hook::consts::{SIGINT, SIGTERM};
    let cannot = |e: std::io::Error| {
        crate::ui::fail!("cannot watch for SIGTERM and SIGINT ({e}), so a stopped service would leave its tunnels open")
            .now("start it again: ulak service run --foreground")
            .into_err()
    };
    let mut signals = signal_hook::iterator::Signals::new([SIGTERM, SIGINT]).map_err(cannot)?;
    std::thread::Builder::new()
        .name("ulak:signals".into())
        .spawn(move || {
            for number in signals.forever() {
                if loop_tx.send(Signal::Stop(number)).is_err() {
                    return;
                }
            }
        })
        .map_err(cannot)?;
    Ok(())
}

/// Did the wall clock jump, and is it big enough to be a suspend?
///
/// `SystemTime` and nothing else. Measured: `Instant` on macOS is
/// `CLOCK_UPTIME_RAW` and saw zero seconds of a 41-hour sleep, and on
/// Linux the same type means the opposite — one portable sensor without
/// reaching for libc, and this is it.
fn woke(last: &mut SystemTime) -> Option<bool> {
    let now = SystemTime::now();
    let jump = now.duration_since(*last).unwrap_or(Duration::ZERO);
    *last = now;
    match jump {
        j if j >= HARD_WAKE => Some(true),
        j if j >= SOFT_WAKE => Some(false),
        _ => None,
    }
}

enum Signal {
    Files(DebounceEventResult),
    Watch {
        stack: String,
        dirs: Vec<PathBuf>,
        excluded: Vec<PathBuf>,
    },
    /// SIGTERM or SIGINT, by number: end the loop and let the workers go.
    Stop(i32),
}

enum Nudge {
    Jobs(Vec<Job>),
    Dirty(String, Option<BTreeSet<PathBuf>>),
    Look,
    Wake { hard: bool },
}

#[derive(Clone)]
struct Job {
    id: String,
    project: Project,
}

struct Fleet {
    signals: Sender<Signal>,
    workers: BTreeMap<String, Worker>,
    jobs: BTreeMap<String, Job>,
    built: BTreeMap<String, intent::Desired>,
    configured: BTreeMap<String, Vec<Option<crate::selection::Stamp>>>,
    settling: BTreeMap<String, Vec<Option<crate::selection::Stamp>>>,
    watched: BTreeMap<String, Watch>,
    complained: BTreeMap<String, String>,
}

struct Watch {
    dirs: Vec<PathBuf>,
    excluded: Vec<PathBuf>,
}

struct Worker {
    tx: Sender<Nudge>,
    handle: std::thread::JoinHandle<()>,
    ssh: Ssh,
    jobs: Vec<Job>,
}

impl Fleet {
    fn new(signals: Sender<Signal>) -> Fleet {
        Fleet {
            signals,
            workers: BTreeMap::new(),
            jobs: BTreeMap::new(),
            built: BTreeMap::new(),
            configured: BTreeMap::new(),
            settling: BTreeMap::new(),
            watched: BTreeMap::new(),
            complained: BTreeMap::new(),
        }
    }

    fn reload(&mut self, debouncer: &mut Debouncer) {
        let catalog = intent::catalog();
        let present: BTreeSet<String> = catalog.iter().map(|(id, _)| id.clone()).collect();
        let nudged: BTreeSet<String> = catalog
            .iter()
            .filter(|(id, _)| intent::take_nudge(id))
            .map(|(id, _)| id.clone())
            .collect();

        let mut reconfigured = Vec::new();
        for (id, desired) in &catalog {
            if !desired.live {
                self.retire(debouncer, id);
                continue;
            }
            let same_intent = self.built.get(id) == Some(desired);
            // Act on an edited layer only once it stood still for a whole reload: editors
            // truncate before writing, and an empty file is valid TOML that protects nothing.
            let seen = match self.jobs.get(id) {
                Some(job) if same_intent => Some(config_stamps(&job.project)),
                _ => None,
            };
            if let Some(now) = &seen {
                if self.configured.get(id) == Some(now) {
                    self.settling.remove(id);
                    continue;
                }
                if self.settling.get(id) != Some(now) {
                    self.settling.insert(id.clone(), now.clone());
                    continue;
                }
            }
            let rebuilt = desired.project_for_stack(id);
            if let (Some(before), Some(job)) = (&seen, self.jobs.get(id))
                && config_stamps(&job.project) != *before
            {
                continue;
            }
            match rebuilt {
                Ok(project) => {
                    self.settling.remove(id);
                    self.complained.remove(id);
                    self.built.insert(id.clone(), desired.clone());
                    // What was read, not what is there now: a later edit is still owed a reload.
                    let stamps = seen.clone().unwrap_or_else(|| config_stamps(&project));
                    self.configured.insert(id.clone(), stamps);
                    if same_intent {
                        reconfigured.push(id.clone());
                    }
                    self.jobs.insert(
                        id.clone(),
                        Job {
                            id: id.clone(),
                            project,
                        },
                    );
                }
                Err(e) => {
                    self.complain(id, &ui::flatten(&e));
                    // A half-written config keeps the running job and its rules.
                    if !(same_intent && self.jobs.contains_key(id)) {
                        self.retire(debouncer, id);
                    }
                }
            }
        }
        let stale: Vec<String> = self
            .jobs
            .keys()
            .filter(|id| !present.contains(*id))
            .cloned()
            .collect();
        for id in stale {
            self.retire(debouncer, &id);
        }
        self.dispatch(&nudged);
        // Only after the job list carried the new rules: the warm plan was walked under the old.
        for id in reconfigured {
            self.nudge(&id, None);
        }
    }

    fn dispatch(&mut self, nudged: &BTreeSet<String>) {
        let mut by_dest: BTreeMap<String, Vec<Job>> = BTreeMap::new();
        let mut homeless: Vec<(String, String)> = Vec::new();
        for job in self.jobs.values() {
            match job.project.ssh_dest() {
                Ok(dest) => by_dest.entry(dest).or_default().push(job.clone()),
                Err(e) => homeless.push((job.id.clone(), ui::flatten(&e))),
            }
        }
        for (id, why) in homeless {
            self.complain(&id, &why);
        }
        for (dest, jobs) in &by_dest {
            self.ensure_worker(dest);
            if let Some(w) = self.workers.get_mut(dest) {
                w.jobs = jobs.clone();
                let _ = w.tx.send(Nudge::Jobs(jobs.clone()));
                if jobs.iter().any(|j| nudged.contains(&j.id)) {
                    let _ = w.tx.send(Nudge::Look);
                }
            }
        }
        let idle: Vec<String> = self
            .workers
            .keys()
            .filter(|d| !by_dest.contains_key(*d))
            .cloned()
            .collect();
        for dest in idle {
            if let Some(w) = self.workers.get_mut(&dest)
                && !w.jobs.is_empty()
            {
                w.jobs.clear();
                let _ = w.tx.send(Nudge::Jobs(Vec::new()));
            }
        }
    }

    fn ensure_worker(&mut self, dest: &str) {
        if self.workers.contains_key(dest) {
            return;
        }
        let ssh = match Ssh::new(dest) {
            Ok(ssh) => ssh,
            Err(e) => {
                ui::render_error(&e);
                return;
            }
        };
        let worker = spawn_worker(dest.to_string(), ssh.clone(), self.signals.clone());
        self.workers.insert(
            dest.to_string(),
            Worker {
                tx: worker.0,
                handle: worker.1,
                ssh,
                jobs: Vec::new(),
            },
        );
    }

    fn keep_workers_alive(&mut self) {
        let dead: Vec<String> = self
            .workers
            .iter()
            .filter(|(_, w)| w.handle.is_finished())
            .map(|(dest, _)| dest.clone())
            .collect();
        for dest in dead {
            ui::warn(&format!(
                "the worker for {dest} stopped unexpectedly — starting it again"
            ));
            let Some(old) = self.workers.remove(&dest) else {
                continue;
            };
            let (tx, handle) = spawn_worker(dest.clone(), old.ssh.clone(), self.signals.clone());
            let _ = tx.send(Nudge::Jobs(old.jobs.clone()));
            self.workers.insert(
                dest,
                Worker {
                    tx,
                    handle,
                    ssh: old.ssh,
                    jobs: old.jobs,
                },
            );
        }
    }

    /// Let every worker go, and wait up to `grace` for each to end.
    /// Returns how many had not: a worker reads its channel between steps,
    /// so one inside a transfer does not see the hang-up until that step
    /// returns. A worker that ends drops its stacks, and a dropped stack
    /// closes its tunnels and clears their pid record (`forward.rs`).
    fn stop(self, grace: Duration) -> usize {
        let handles: Vec<std::thread::JoinHandle<()>> = self
            .workers
            .into_values()
            // Dropping the only sender is the hang-up `Dest::run` ends on.
            .map(|worker| worker.handle)
            .collect();
        let deadline = Instant::now() + grace;
        while handles.iter().any(|h| !h.is_finished()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        handles.iter().filter(|h| !h.is_finished()).count()
    }

    fn wake(&mut self, hard: bool) {
        if self.workers.is_empty() {
            return;
        }
        if hard {
            ui::dim("the clock jumped — assuming every connection is dead and rebuilding");
        }
        for w in self.workers.values() {
            let _ = w.tx.send(Nudge::Wake { hard });
        }
    }

    fn on_files(&mut self, result: DebounceEventResult) {
        let mut touched: BTreeMap<String, Option<BTreeSet<PathBuf>>> = BTreeMap::new();
        match result {
            Ok(events) if events.iter().any(|e| e.need_rescan()) => {
                touched.extend(self.watched.keys().map(|id| (id.clone(), None)));
            }
            Ok(events) => {
                for path in events
                    .iter()
                    .filter(|e| !is_read_only_event(&e.kind))
                    .flat_map(|e| e.paths.iter())
                {
                    for (stack, watch) in &self.watched {
                        if watch.covers(path) {
                            touched
                                .entry(stack.clone())
                                .or_insert_with(|| Some(BTreeSet::new()))
                                .as_mut()
                                .map(|paths| paths.insert(path.clone()));
                        }
                    }
                }
            }
            Err(errors) => {
                ui::warn(&format!(
                    "file watcher hiccup ({} error(s)) — reconciling everything",
                    errors.len()
                ));
                touched.extend(self.watched.keys().map(|id| (id.clone(), None)));
            }
        }
        for (stack, paths) in touched {
            self.nudge(&stack, paths);
        }
    }

    fn on_watch(
        &mut self,
        debouncer: &mut Debouncer,
        stack: String,
        dirs: Vec<PathBuf>,
        excluded: Vec<PathBuf>,
    ) {
        if let Some(old) = self.watched.get(&stack)
            && old.dirs == dirs
        {
            self.watched.insert(stack, Watch { dirs, excluded });
            return;
        }
        self.unwatch(debouncer, &stack);
        for dir in &dirs {
            // `unwatch` is path-wide, so one physical watch serves every stack over these dirs.
            let already_watched = self.watched.values().any(|w| w.dirs.contains(dir));
            if !already_watched && let Err(e) = debouncer.watch(dir, RecursiveMode::Recursive) {
                ui::warn(&format!("cannot watch {}: {e}", dir.display()));
            }
        }
        self.watched.insert(stack, Watch { dirs, excluded });
    }

    fn unwatch(&mut self, debouncer: &mut Debouncer, stack: &str) {
        if let Some(old) = self.watched.remove(stack) {
            for dir in &old.dirs {
                if !self.watched.values().any(|w| w.dirs.contains(dir)) {
                    let _ = debouncer.unwatch(dir);
                }
            }
        }
    }

    fn retire(&mut self, debouncer: &mut Debouncer, stack: &str) {
        self.unwatch(debouncer, stack);
        self.jobs.remove(stack);
        self.built.remove(stack);
        self.configured.remove(stack);
        self.settling.remove(stack);
    }

    fn nudge(&self, stack: &str, paths: Option<BTreeSet<PathBuf>>) {
        let Some(job) = self.jobs.get(stack) else {
            return;
        };
        let Ok(dest) = job.project.ssh_dest() else {
            return;
        };
        if let Some(w) = self.workers.get(&dest) {
            let _ = w.tx.send(Nudge::Dirty(stack.to_string(), paths));
        }
    }

    fn complain(&mut self, stack: &str, what: &str) {
        if self.complained.get(stack).map(String::as_str) == Some(what) {
            return;
        }
        self.complained.insert(stack.to_string(), what.to_string());
        ui::warn(&format!("stack {stack}: {what}"));
    }
}

impl Watch {
    fn covers(&self, path: &Path) -> bool {
        self.dirs.iter().any(|d| path.starts_with(d))
            && !self.excluded.iter().any(|ex| path.starts_with(ex))
    }
}

type Debouncer = notify_debouncer_full::Debouncer<
    notify_debouncer_full::notify::RecommendedWatcher,
    notify_debouncer_full::RecommendedCache,
>;

fn spawn_worker(
    dest: String,
    ssh: Ssh,
    signals: Sender<Signal>,
) -> (Sender<Nudge>, std::thread::JoinHandle<()>) {
    let (tx, rx) = channel::<Nudge>();
    let handle = std::thread::Builder::new()
        .name(format!("ulak:{dest}"))
        .spawn(move || Dest::new(dest, ssh, signals).run(rx))
        .expect("cannot start a worker thread");
    (tx, handle)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Link {
    Up,
    Down { attempts: u32 },
    Blocked,
}

impl Link {
    fn word(self) -> &'static str {
        match self {
            Link::Up => "up",
            Link::Down { .. } => "down",
            Link::Blocked => "blocked",
        }
    }
}

struct Live {
    project: Project,
    fp: Option<Footprint>,
    tunnels: Option<Tunnels>,
    reverse: Option<Reverses>,
    // Cleared only once the workspace lock is in hand, so a tick skipped for a human keeps it.
    dirty: bool,
    pending: Option<BTreeSet<PathBuf>>,
    session: sync::Session,
    due: Instant,
    stack_up: bool,
    running_services: BTreeSet<String>,
    blocked: Option<String>,
    last_sync: u64,
    pulled_total: u64,
    trouble: Option<String>,
    conflicts: Vec<String>,
    said: BTreeSet<String>,
    watched: Vec<PathBuf>,
}

impl Live {
    fn new(project: Project, id: &str) -> Live {
        let previous = intent::read_status(id);
        Live {
            project,
            fp: None,
            tunnels: None,
            reverse: None,
            dirty: true,
            pending: None,
            session: sync::Session::default(),
            due: Instant::now(),
            stack_up: false,
            running_services: BTreeSet::new(),
            blocked: None,
            last_sync: previous.as_ref().map(|s| s.last_sync_unix).unwrap_or(0),
            pulled_total: previous.as_ref().map(|s| s.pulled_total).unwrap_or(0),
            trouble: None,
            conflicts: previous.map(|s| s.conflicts).unwrap_or_default(),
            said: BTreeSet::new(),
            watched: Vec::new(),
        }
    }

    fn say(&mut self, msg: &str) {
        if self.said.insert(msg.to_string()) {
            ui::warn(msg);
        }
    }
}

struct Dest {
    dest: String,
    ssh: Ssh,
    signals: Sender<Signal>,
    link: Link,
    since: u64,
    next_probe: Instant,
    stacks: BTreeMap<String, Live>,
    trouble: Option<String>,
    said_trouble: Option<String>,
}

impl Dest {
    fn new(dest: String, ssh: Ssh, signals: Sender<Signal>) -> Dest {
        Dest {
            dest,
            ssh,
            signals,
            link: Link::Down { attempts: 0 },
            since: intent::now_unix(),
            next_probe: Instant::now(),
            stacks: BTreeMap::new(),
            trouble: None,
            said_trouble: None,
        }
    }

    fn run(mut self, rx: Receiver<Nudge>) {
        loop {
            match rx.recv_timeout(self.wait()) {
                Ok(nudge) => self.accept(nudge),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            for nudge in rx.try_iter().take(1024) {
                self.accept(nudge);
            }
            self.step();
        }
    }

    fn accept(&mut self, nudge: Nudge) {
        match nudge {
            Nudge::Jobs(jobs) => self.take(jobs),
            Nudge::Dirty(id, paths) => {
                if let Some(m) = self.stacks.get_mut(&id) {
                    m.dirty = true;
                    match (&mut m.pending, paths) {
                        (Some(pending), Some(paths)) => pending.extend(paths),
                        (_, None) => m.pending = None,
                        (None, Some(_)) => {}
                    }
                }
            }
            Nudge::Look => {
                // Restart the ladder like `on_wake`: each failed probe burns a rung, so
                // commands typed during an outage would otherwise declare the link Blocked.
                if let Link::Down { .. } | Link::Blocked = self.link {
                    self.set_link(Link::Down { attempts: 0 });
                }
                self.next_probe = Instant::now();
            }
            Nudge::Wake { hard } => self.on_wake(hard),
        }
    }

    fn wait(&self) -> Duration {
        if self.stacks.is_empty() {
            return TICK * 5;
        }
        let now = Instant::now();
        let mut next = self.next_probe;
        if self.link == Link::Up {
            // A blocked stack's past `due` would pin this destination-wide sleep at the floor;
            // only a probe can unblock it, and `next_probe` already schedules that.
            for m in self
                .stacks
                .values()
                .filter(|m| m.stack_up && m.blocked.is_none())
            {
                next = next.min(m.due);
                if m.session.indexed() || m.session.pending() {
                    next = next.min(now + Duration::from_millis(100));
                }
            }
        }
        next.saturating_duration_since(now)
            .max(Duration::from_millis(50))
    }

    fn take(&mut self, jobs: Vec<Job>) {
        let wanted: BTreeSet<String> = jobs.iter().map(|j| j.id.clone()).collect();
        self.stacks.retain(|id, _| wanted.contains(id));
        for job in jobs {
            match self.stacks.get_mut(&job.id) {
                Some(live) => {
                    if live.project.config.sync != job.project.config.sync {
                        // Paths gathered so far were judged under the old rules.
                        live.watched.clear();
                        live.dirty = true;
                        live.pending = None;
                    }
                    live.project = job.project;
                }
                None => {
                    let live = Live::new(job.project, &job.id);
                    self.stacks.insert(job.id, live);
                }
            }
        }
    }

    // Hard wakes bury the master instead of asking: `ssh -O check` reports a dead link as alive.
    fn on_wake(&mut self, hard: bool) {
        if hard {
            for m in self.stacks.values_mut() {
                m.tunnels = None;
                m.reverse = None;
                m.session = sync::Session::default();
                m.running_services.clear();
                m.dirty = true;
                m.pending = None;
            }
            self.ssh.close_master();
            self.set_link(Link::Down { attempts: 0 });
        } else if let Link::Down { .. } | Link::Blocked = self.link {
            self.set_link(Link::Down { attempts: 0 });
        }
        self.next_probe = Instant::now();
    }

    fn step(&mut self) {
        if self.stacks.is_empty() {
            return;
        }
        if Instant::now() >= self.next_probe {
            self.probe();
            self.publish();
        }
        if self.link != Link::Up {
            return;
        }
        let ids: Vec<String> = self.stacks.keys().cloned().collect();
        let mut worked = false;
        for id in ids {
            worked |= self.tend(&id);
        }
        if worked {
            self.publish();
        }
    }

    fn probe(&mut self) {
        let silent = self.stacks.values().all(|m| !m.stack_up);
        let script = self.probe_script();
        // The ladder spaces attempts, not gaps: a failed connect already spent its timeout.
        let attempted = Instant::now();
        let result = if silent {
            self.ssh.probe_direct(&script)
        } else {
            self.ssh.probe(&script)
        };

        let out = match result {
            Ok(out) if !out.timed_out && out.status.code() != Some(255) => out,
            Ok(out) => {
                let why = ssh_trouble(&self.dest, &String::from_utf8_lossy(&out.stderr));
                return self.link_failed(attempted, why);
            }
            Err(_) => return self.link_failed(attempted, None),
        };
        let sighting = parse_probe(&String::from_utf8_lossy(&out.stdout));

        let was = self.link;
        self.trouble = None;
        self.said_trouble = None;
        self.set_link(Link::Up);
        if !matches!(was, Link::Up) {
            for m in self.stacks.values_mut() {
                m.dirty = true;
                m.pending = None;
                m.said.clear();
            }
        }
        let dest = self.dest.clone();
        for (id, m) in &mut self.stacks {
            let identity = m.project.compose_identity();
            let was_up = m.stack_up;
            let containers = sighting
                .containers
                .get(&identity)
                .map(Vec::as_slice)
                .unwrap_or_default();
            m.stack_up = if sighting.labels_readable {
                !containers.is_empty()
            } else {
                was_up
            };
            if sighting.labels_readable {
                m.running_services = crate::compose::running_services(containers);
            }
            if was_up && !m.stack_up {
                m.tunnels = None;
                m.reverse = None;
                m.session = sync::Session::default();
                m.said.clear();
            }
            if !was_up && m.stack_up {
                m.trouble = None;
                m.said.clear();
            }
            let workspace_id = m.project.workspace_id();
            m.blocked = if !sighting.labels_readable {
                Some(format!(
                    "Docker's Compose ownership labels on {dest} could not be read, so the service will not sync or keep tunnels — inspect them: ssh {dest} docker ps"
                ))
            } else {
                let sync = crate::management::root_command(&m.project, &["sync"]);
                mismatch(workspace_id, sighting.manifests.get(id), &dest, &sync)
                    .or_else(|| running_workspace_mismatch(&m.project, containers, &dest))
            };
            if let Some(why) = m.blocked.clone() {
                m.tunnels = None;
                m.reverse = None;
                m.session = sync::Session::default();
                m.say(&why);
            }
        }
        let busy = sighting.engine
            && (!sighting.labels_readable
                || self
                    .stacks
                    .values()
                    .any(|m| m.stack_up && m.blocked.is_none()));
        self.next_probe = Instant::now()
            + if busy {
                PROBE_EVERY
            } else {
                SILENT_PROBE_EVERY
            };
    }

    // Not through `config::bind`: a stale footprint cache would turn this into a bootstrap.
    fn probe_script(&self) -> String {
        let mut script = ps_one_round();
        for (id, m) in &self.stacks {
            script.push_str("printf '==ULAK:manifest %s==\\n' ");
            script.push_str(&sh_quote(id));
            script.push('\n');
            script.push_str("cat ");
            script.push_str(&sh_quote(&m.project.remote_manifest_path()));
            script.push_str(" 2>/dev/null\necho\n");
        }
        script
    }

    fn link_failed(&mut self, attempted: Instant, why: Option<String>) {
        // Observers and writers retire before their SSH master.
        for m in self.stacks.values_mut() {
            m.session = sync::Session::default();
        }
        if let Some(why) = &why
            && self.said_trouble.as_ref() != Some(why)
        {
            self.said_trouble = Some(why.clone());
            ui::warn(why);
        }
        self.trouble = why;
        let attempts = match self.link {
            Link::Down { attempts } => attempts + 1,
            Link::Up => {
                self.ssh.close_master();
                ui::warn(&format!(
                    "{} stopped answering — retrying, and everything will be rebuilt when it is back",
                    self.dest
                ));
                1
            }
            Link::Blocked => BACKOFF.len() as u32 + 1,
        };
        for m in self.stacks.values_mut() {
            m.tunnels = None;
            m.reverse = None;
            m.running_services.clear();
        }
        let (rung, link) = match BACKOFF.get(attempts as usize - 1) {
            Some(secs) => (Duration::from_secs(*secs), Link::Down { attempts }),
            None => (BLOCKED_EVERY, Link::Blocked),
        };
        self.set_link(link);
        self.next_probe = (attempted + rung).max(Instant::now());
        self.publish();
    }

    fn set_link(&mut self, link: Link) {
        if self.link.word() != link.word() {
            self.since = intent::now_unix();
        }
        self.link = link;
    }

    fn tend(&mut self, id: &str) -> bool {
        let Some(m) = self.stacks.get(id) else {
            return false;
        };
        if m.blocked.is_some() {
            return false;
        }
        if !m.stack_up {
            let up = crate::management::compose_command(&m.project, &["up", "-d"]);
            let had = m.tunnels.is_some() || m.reverse.is_some();
            if let Some(m) = self.stacks.get_mut(id) {
                m.tunnels = None;
                m.reverse = None;
                m.trouble = Some(format!(
                    "{STACK_DOWN} {} — nothing is synced or tunneled until: {up}",
                    self.dest,
                ));
            }
            return had;
        }
        // Move `due` on failure: a failed resolve caches nothing, and a past `due` spins `wait()`.
        if !self.resolve(id) {
            if let Some(m) = self.stacks.get_mut(id) {
                m.due = Instant::now() + RESOLVE_FAILED_RETRY;
            }
            return true;
        }
        let tunnels_changed = self.tunnel(id);

        let Some(m) = self.stacks.get(id) else {
            return tunnels_changed;
        };
        if !m.dirty && !m.session.pending() && Instant::now() < m.due {
            return tunnels_changed;
        }
        self.reconcile(id);
        true
    }

    fn resolve(&mut self, id: &str) -> bool {
        let Dest {
            ssh,
            dest,
            stacks,
            signals,
            ..
        } = self;
        let Some(m) = stacks.get_mut(id) else {
            return false;
        };
        let mut fp = match footprint::resolve_cached(&m.project, ssh, dest) {
            Ok(fp) => fp,
            Err(e) => {
                let msg = ui::flatten(&e);
                m.trouble = Some(msg.clone());
                m.say(&msg);
                return false;
            }
        };
        m.project.adopt_existing_stack(&mut fp);
        let dirs = fp.watch_dirs();
        if dirs != m.watched {
            let excluded = excluded_subtrees(&m.project, &fp);
            m.watched = dirs.clone();
            let _ = signals.send(Signal::Watch {
                stack: id.to_string(),
                dirs,
                excluded,
            });
        }
        m.fp = Some(fp);
        true
    }

    fn tunnel(&mut self, id: &str) -> bool {
        let Dest { ssh, stacks, .. } = self;
        let Some(m) = stacks.get_mut(id) else {
            return false;
        };
        if !m.project.config.forward.auto {
            m.tunnels = None;
            m.reverse = None;
            return false;
        }
        let Some(fp) = &m.fp else { return false };
        let doctor = crate::management::root_command(&m.project, &["doctor"]);
        let plan = match forward::plan(fp, &doctor, &m.project.config.forward) {
            Ok(plan) => plan,
            Err(e) => {
                m.say(&ui::flatten(&e));
                return false;
            }
        };
        for w in &plan.warnings {
            m.say(w);
        }

        // A labelled block, not an early exit: the reverse tunnels are tended on every pass.
        // `covers` counts a blocked port as covered, so a freed one needs its own check.
        let local = 'local: {
            let mut freed = false;
            let mut changed = false;
            if let Some(open) = &mut m.tunnels
                && !open.died()
            {
                if open.covers(&plan.wanted) {
                    freed = open.a_blocked_port_came_free();
                    if !freed {
                        break 'local false;
                    }
                } else {
                    changed = true;
                }
            }
            let stopped = m.tunnels.take().is_some_and(|t| t.was_running());
            if freed {
                m.say("a port that was busy is free again — opening the tunnels for it");
            } else if changed {
                m.say("the ports to forward changed — reopening the tunnels");
            } else if stopped {
                m.say("the port tunnels stopped — opening them again");
            }
            if plan.wanted.is_empty() {
                break 'local false;
            }
            match Tunnels::open(ssh, id, plan.wanted) {
                Ok(tunnels) => {
                    for t in tunnels.blocked() {
                        m.say(&format!(
                            "{} NOT tunneled ({}) — something on this machine already listens there; who: lsof -i :{}{}",
                            t.local_port,
                            crate::intent::forward_target(&t.service, t.reported_remote()),
                            t.local_port,
                            blocked_hint(t)
                        ));
                    }
                    m.tunnels = Some(tunnels);
                    true
                }
                Err(e) => {
                    m.say(&ui::flatten(&e));
                    false
                }
            }
        };
        let reversed = tend_reverse(ssh, id, m, plan.reverse);
        local || reversed
    }

    fn reconcile(&mut self, id: &str) {
        let Dest { ssh, stacks, .. } = self;
        let Some(m) = stacks.get_mut(id) else {
            return;
        };
        let Some(fp) = m.fp.clone() else { return };

        // Never wait for a human's lock, but move `due`: a past one spins `wait()` at 20 Hz.
        let workspace_id = m.project.workspace_id();
        let lock = match WorkspaceLock::try_acquire(workspace_id) {
            Ok(Some(lock)) => lock,
            Ok(None) => {
                m.due = Instant::now() + LOCK_HELD_RETRY;
                return;
            }
            Err(e) => {
                m.say(&ui::flatten(&e));
                m.due = Instant::now() + LOCK_HELD_RETRY;
                return;
            }
        };
        m.dirty = false;
        let paths = if Instant::now() >= m.due {
            m.due = Instant::now() + IDLE_RECONCILE;
            if m.session.indexed() {
                m.session.audit();
                m.pending.take()
            } else {
                None
            }
        } else {
            m.pending.take()
        };
        m.pending = Some(BTreeSet::new());
        if paths.is_none() {
            m.due = Instant::now() + IDLE_RECONCILE;
        }

        let result = sync::reconcile_changes(
            &m.project,
            &fp,
            ssh,
            &sync::SyncOptions {
                dry_run: false,
                max_delete_override: None,
                quiet: true,
                over_budget: sync::OverBudget::Report,
            },
            &mut m.session,
            paths.as_ref(),
        );
        drop(lock);

        match result {
            Ok(report) => {
                m.last_sync = intent::now_unix();
                m.pulled_total += report.pulled as u64;
                m.trouble = None;
                m.said.remove("reconcile");
                if report.pushed + report.deleted + report.pulled > 0 {
                    ui::dim(&format!(
                        "{id}: {} pushed, {} deleted, {} came back",
                        report.pushed, report.deleted, report.pulled
                    ));
                }
                m.trouble = reconcile_trouble(
                    &report.conflicts,
                    report.pending_deletions,
                    report.pending_why,
                    |tail| crate::management::root_command(&m.project, tail),
                );
                m.conflicts = report.conflicts;
            }
            Err(e) => {
                let msg = ui::flatten(&e);
                m.trouble = Some(msg.clone());
                m.say(&msg);
                m.dirty = true;
                m.pending = None;
            }
        }
    }

    fn publish(&self) {
        for (id, m) in &self.stacks {
            let mut tunnels = m.tunnels.as_ref().map(Tunnels::states).unwrap_or_default();
            mark_service_running(&mut tunnels, &m.running_services);
            let reverse = m.reverse.as_ref().map(Reverses::states).unwrap_or_default();
            let note = m
                .blocked
                .clone()
                .or_else(|| self.trouble.clone())
                .or_else(|| m.trouble.clone())
                .or_else(|| {
                    let shut: Vec<String> = tunnels
                        .iter()
                        .filter(|t| !t.open)
                        .map(|t| t.port.to_string())
                        .collect();
                    (!shut.is_empty()).then(|| {
                        format!(
                            "port(s) taken on this machine, not tunneled: {}",
                            shut.join(", ")
                        )
                    })
                })
                .or_else(|| {
                    let refused: Vec<String> = reverse
                        .iter()
                        .filter(|r| !r.open)
                        .map(|r| r.remote_port.to_string())
                        .collect();
                    (!refused.is_empty()).then(|| {
                        format!(
                            "server port(s) not reverse-forwarded, retried about once a minute: {}",
                            refused.join(", ")
                        )
                    })
                });
            let _ = intent::write_status(
                id,
                &Status {
                    schema: intent::SCHEMA,
                    updated_unix: intent::now_unix(),
                    connection: self.link.word().to_string(),
                    since_unix: self.since,
                    tunnels,
                    last_sync_unix: m.last_sync,
                    pulled_total: m.pulled_total,
                    note,
                    conflicts: m.conflicts.clone(),
                    reverse,
                },
            );
        }
    }
}

/// The stack's own trouble after a successful reconcile, in one note.
///
/// A conflict leads: it is a file whose edits reach neither end, and
/// unlike a pending deletion nothing a later sync does on its own will
/// settle it. `ulak sync` alone does not either — it holds the file again
/// — so the next step names what settles it first. Both facts are kept
/// when both hold; `note` is the one sentence `stack_complaint` repeats.
/// What a pending deletion needs depends on why it was left, and
/// `sync::pending_note` owns that sentence for `status` and `doctor` too.
fn reconcile_trouble(
    conflicts: &[String],
    pending_deletions: usize,
    pending_why: sync::Unapplied,
    root_command: impl Fn(&[&str]) -> String,
) -> Option<String> {
    let held = conflict_note(conflicts, &root_command(&["sync"]));
    let pending = (pending_deletions > 0).then(|| {
        let note = sync::pending_note(pending_deletions, pending_why, &root_command);
        format!("{} — {}", note.fact, note.next)
    });
    match (held, pending) {
        (Some(held), Some(pending)) => Some(format!("{held}; also {pending}")),
        (held, pending) => held.or(pending),
    }
}

const NAMED_CONFLICTS: usize = 3;

fn conflict_note(conflicts: &[String], sync: &str) -> Option<String> {
    if conflicts.is_empty() {
        return None;
    }
    let mut names = conflicts
        .iter()
        .take(NAMED_CONFLICTS)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if conflicts.len() > NAMED_CONFLICTS {
        names.push_str(&format!(" and {} more", conflicts.len() - NAMED_CONFLICTS));
    }
    Some(format!(
        "sync conflict in {} file(s): {names} — both copies are kept and neither is synced; make the local and server copies agree, then: {sync}",
        conflicts.len()
    ))
}

fn mark_service_running(tunnels: &mut [crate::intent::TunnelState], running: &BTreeSet<String>) {
    for t in tunnels.iter_mut().filter(|t| !t.service.is_empty()) {
        t.service_running = Some(running.contains(&t.service));
    }
}

fn excluded_subtrees(project: &Project, fp: &Footprint) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let build = fp.build_filter();
    let rules = project.sync_rules();
    fp.sync_dirs()
        .iter()
        .flat_map(|dir| {
            crate::walk::plan_in(&fp.anchor, dir, &rules, &build)
                .map(|plan| {
                    plan.excludes
                        .iter()
                        .map(|rel| fp.anchor.join(std::ffi::OsString::from_vec(rel.clone())))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
        .chain(protected_subtrees(&fp.anchor, &rules.protect))
        .collect()
}

fn tend_reverse(ssh: &Ssh, id: &str, m: &mut Live, wanted: Vec<ReversePort>) -> bool {
    if wanted.is_empty() {
        return m.reverse.take().is_some();
    }
    let (changed, said) = match &mut m.reverse {
        Some(live) if live.covers(&wanted) => {
            let mut said = live.reap(ssh);
            let reaped = !said.is_empty();
            let (retried, again) = live.revive(ssh);
            said.extend(again);
            (reaped || retried, said)
        }
        _ => {
            if m.reverse.take().is_some() {
                m.say("the reverse tunnels changed — reopening them");
            }
            let (live, said) = Reverses::open(ssh, id, wanted);
            m.reverse = Some(live);
            (true, said)
        }
    };
    for line in &said {
        m.say(line);
    }
    changed
}

fn blocked_hint(t: &forward::Tunnel) -> String {
    if t.is_extra() {
        return match t.remapped() {
            None => format!(
                "; or bring it home elsewhere: [forward] extra = [\"{}:{}\"]",
                suggested_local(t.remote_port),
                t.remote_port
            ),
            Some(server) => format!(
                "; it is the local port chosen for server port {server} — pick another in [forward] extra (or in the remap that moved it)"
            ),
        };
    }
    match t.remapped() {
        Some(server) => format!(
            "; it is server port {server}'s remapped local port — pick another in [forward] remap"
        ),
        None => format!(
            "; or bring it home elsewhere: [forward] remap = {{ \"{}\" = {} }}",
            t.remote_port,
            suggested_local(t.remote_port)
        ),
    }
}

fn suggested_local(remote: u32) -> String {
    match remote + 10_000 {
        p if p <= 65_535 => p.to_string(),
        _ => "<a free local port>".to_string(),
    }
}

fn config_stamps(project: &Project) -> Vec<Option<crate::selection::Stamp>> {
    let home = crate::config::find_config_home(&project.inv.project_dir);
    [
        Some(home.join(crate::config::PROJECT_CONFIG)),
        Some(home.join(crate::config::LOCAL_CONFIG)),
        crate::config::global_layer_path(),
    ]
    .into_iter()
    .map(|path| {
        let meta = std::fs::metadata(path?).ok()?;
        Some(crate::selection::Stamp::from_metadata(&meta))
    })
    .collect()
}

fn protected_subtrees(anchor: &Path, protect: &[String]) -> Vec<PathBuf> {
    protect
        .iter()
        .filter_map(|p| crate::walk::protect_entry(p))
        .map(|p| anchor.join(p))
        .collect()
}

// One docker process: `ps` then `inspect` races a container exit, and unreadable labels block.
fn ps_one_round() -> String {
    format!(
        "{} 2>/dev/null || echo ULAK_NO_ENGINE\n",
        crate::compose::running_labels_script()
    )
}

const MANIFEST_MARK: &str = "==ULAK:manifest ";

#[derive(Debug, Default, PartialEq)]
struct Sighting {
    engine: bool,
    labels_readable: bool,
    containers: BTreeMap<String, Vec<crate::compose::ContainerLabels>>,
    manifests: BTreeMap<String, String>,
}

fn parse_probe(text: &str) -> Sighting {
    let mut s = Sighting {
        engine: true,
        labels_readable: true,
        ..Sighting::default()
    };
    let mut workspace: Option<String> = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(MANIFEST_MARK) {
            workspace = rest.strip_suffix("==").map(str::to_string);
            continue;
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match &workspace {
            Some(id) => {
                if let Some(uuid) = uuid_of(line) {
                    s.manifests.insert(id.clone(), uuid);
                }
            }
            None if line == "ULAK_NO_ENGINE" => s.engine = false,
            None => {
                let Ok(labels) = serde_json::from_str::<crate::compose::ContainerLabels>(line)
                else {
                    s.labels_readable = false;
                    continue;
                };
                if let Some(project) = crate::compose::container_project(&labels) {
                    s.containers
                        .entry(project.to_string())
                        .or_default()
                        .push(labels);
                }
            }
        }
    }
    s
}

fn uuid_of(json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    Some(value.get("uuid")?.as_str()?.to_string())
}

fn running_workspace_mismatch(
    project: &Project,
    containers: &[crate::compose::ContainerLabels],
    dest: &str,
) -> Option<String> {
    let ownership = crate::compose::workspace_use(containers, &project.remote_workspace_root());
    let kind = match ownership {
        crate::compose::WorkspaceUse::Absent | crate::compose::WorkspaceUse::All => return None,
        crate::compose::WorkspaceUse::Other => "a different transported workspace",
        crate::compose::WorkspaceUse::Mixed => "mixed transported workspaces",
    };
    let recreate = crate::management::compose_command(
        project,
        &["up", "-d", "--force-recreate", "--remove-orphans"],
    );
    Some(format!(
        "Docker project {} on {dest} is running from {kind}, not wholly from {} — the service will not sync this workspace or keep its tunnels. From the checkout that should own the whole stack, recreate it: {recreate}",
        project.compose_identity(),
        project.remote_dir_shown()
    ))
}

fn mismatch(id: &str, on_server: Option<&String>, dest: &str, sync: &str) -> Option<String> {
    let server_uuid = on_server?;
    let mine = crate::invocation::recorded_uuid(id)?;
    if *server_uuid == mine {
        return None;
    }
    Some(format!(
        "this machine's claim on the workspace at {dest} does not match the one there, so the service will not touch it — two clients maintaining one workspace delete each other's files forever. If that workspace is somebody else's, configure a different [workspace] namespace here. If it is YOURS (this machine refused it once, or its state was reset), take it back: rm {}   then: {sync}",
        crate::intent::workspace_dir_path(id)
            .map(|d| d.join("uuid").display().to_string())
            .unwrap_or_else(|| format!("~/.local/state/ulak/workspaces/{id}/uuid"))
    ))
}

// With no agent and no tty, ssh skips a locked key silently: its stderr matches a wrong key's.
fn ssh_trouble(dest: &str, stderr: &str) -> Option<String> {
    let said = |s: &str| stderr.contains(s);
    if said("Permission denied") || said("Too many authentication failures") {
        return Some(format!(
            "{dest} refused every ssh key — and a service running in the background has no terminal to type a passphrase into. If your key has one, unlock it once: ssh-add   (to see what the server says: ssh {dest} true)"
        ));
    }
    if said("sign_and_send_pubkey") || said("agent refused operation") {
        return Some(format!(
            "the ssh agent would not sign for {dest} — the key it was holding is locked or gone. Add it again: ssh-add"
        ));
    }
    // The banner first: a CHANGED key prints it and then the same last
    // line an UNKNOWN host prints alone (both measured outputs are in the
    // test beside this). One has a stale entry to remove; the other has
    // no entry, and `ssh-keygen -R` would remove nothing.
    if said("REMOTE HOST IDENTIFICATION HAS CHANGED") {
        return Some(format!(
            "{dest} is presenting a different host key than the one in ~/.ssh/known_hosts, so Ulak will not connect. If you rebuilt that server on purpose: ssh-keygen -R {dest}"
        ));
    }
    if said("Host key verification failed") {
        return Some(format!(
            "{dest} has no host key in known_hosts yet, and a service running in the background has no terminal to confirm one in, so Ulak will not connect. Check and accept it once from a terminal: ssh {dest} true   (if you pin keys with ULAK_KNOWN_HOSTS, add this server's verified key to it instead)"
        ));
    }
    if said("Could not resolve hostname") {
        return Some(format!(
            "{dest} does not resolve on this network — check the name, or whether your VPN is up"
        ));
    }
    None
}

// inotify reports opens and reads as `Access`; counting Ulak's own reads loops the reconcile.
fn is_read_only_event(kind: &notify_debouncer_full::notify::EventKind) -> bool {
    use notify_debouncer_full::notify::EventKind;
    use notify_debouncer_full::notify::event::{AccessKind, AccessMode};
    matches!(
        kind,
        EventKind::Access(kind) if !matches!(kind, AccessKind::Close(AccessMode::Write))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_edit_to_a_configuration_layer_reaches_the_running_service() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("compose.yaml"), "services: {}\n").unwrap();
        let project_layer = dir.join(crate::config::PROJECT_CONFIG);
        std::fs::write(&project_layer, "[sync]\nexclude = [\"a\"]\n").unwrap();
        let inv = crate::invocation::Invocation::capture_in(dir, &[], BTreeMap::new()).unwrap();
        let project = Project::locate_from(inv).unwrap();

        let before = config_stamps(&project);
        assert_eq!(config_stamps(&project), before, "nothing moved");
        std::fs::write(
            dir.join(crate::config::LOCAL_CONFIG),
            "[sync]\nexclude = [\"b\"]\n",
        )
        .unwrap();
        let local = config_stamps(&project);
        assert_ne!(local, before, "a checkout layer appeared");
        std::fs::write(&project_layer, "[sync]\nexclude = [\"a\", \"c\"]\n").unwrap();
        let edited = config_stamps(&project);
        assert_ne!(edited, local, "the project layer changed");
        let target = tmp.path().join("dotfiles-ulak.toml");
        std::fs::write(&target, "[sync]\nexclude = [\"d\"]\n").unwrap();
        std::fs::remove_file(dir.join(crate::config::LOCAL_CONFIG)).unwrap();
        std::os::unix::fs::symlink(&target, dir.join(crate::config::LOCAL_CONFIG)).unwrap();
        let linked = config_stamps(&project);
        std::fs::write(&target, "[sync]\nexclude = [\"d\", \"e\"]\n").unwrap();
        assert_ne!(config_stamps(&project), linked, "an edit through a link");

        let app = dir.join("app");
        std::fs::create_dir(&app).unwrap();
        std::fs::write(app.join("compose.yaml"), "services: {}\n").unwrap();
        let inv = crate::invocation::Invocation::capture_in(&app, &[], BTreeMap::new()).unwrap();
        let nested = Project::locate_from(inv).unwrap();
        assert_eq!(
            nested.config_home.canonicalize().unwrap(),
            dir.canonicalize().unwrap()
        );
        let inherited = config_stamps(&nested);
        std::fs::write(
            app.join(crate::config::LOCAL_CONFIG),
            "[sync]\nexclude = [\"f\"]\n",
        )
        .unwrap();
        assert_ne!(
            config_stamps(&nested),
            inherited,
            "a nearer layer takes over"
        );

        let mine = include_str!("service.rs");
        let body = |name: &str| {
            let at = mine.find(name).expect("the function exists");
            &mine[at..][..mine[at..].find("\n    }\n").expect("the function ends")]
        };
        let reload = body("fn reload(&mut self");
        assert!(reload.contains("config_stamps(&job.project)"));
        let dispatch = reload.find("self.dispatch(&nudged)").expect("dispatch");
        let full = reload
            .find("self.nudge(&id, None)")
            .expect("a full reconcile is asked for");
        assert!(
            dispatch < full,
            "the reconcile would run under the rules the worker still holds"
        );
        assert!(
            reload.contains("if !(same_intent && self.jobs.contains_key(id))"),
            "a half-written layer must not take a running stack down"
        );
        let waits = reload
            .find("self.settling.get(id) != Some(now)")
            .expect("an edit is acted on only once it has stood still");
        let rebuilds = reload
            .find("desired.project_for_stack(id)")
            .expect("the rebuild");
        assert!(waits < rebuilds, "the wait has to come before the rebuild");
        assert!(
            reload.contains("seen.clone().unwrap_or_else(|| config_stamps(&project))"),
            "an edit made after the read would be recorded as already applied"
        );
        let take = body("fn take(&mut self");
        assert!(
            take.contains("live.watched.clear()"),
            "the watcher would keep skipping what the old rules excluded"
        );
        assert!(
            take.contains("live.dirty = true") && take.contains("live.pending = None"),
            "a warm pass would run on paths judged under the old rules"
        );
    }

    #[test]
    fn nothing_that_cannot_advance_drags_the_sleep_to_its_floor() {
        let mine = include_str!("service.rs");

        let at = mine.find("fn wait(&self)").expect("wait exists");
        let wait = &mine[at..][..mine[at..].find("\n    }\n").expect("wait ends")];
        assert!(
            wait.contains("blocked.is_none()"),
            "wait() paces itself by a workspace that is blocked, and only a probe \
             can unblock one — so every other workspace on this destination is \
             tended at the 50 ms floor with it"
        );

        let at = mine.find("fn tend(&mut self").expect("tend exists");
        let tend = &mine[at..][..mine[at..].find("\n    }\n").expect("tend ends")];
        let resolve_at = tend.find("if !self.resolve(id)").expect("tend resolves");
        let arm = &tend[resolve_at..][..tend[resolve_at..]
            .find("\n        }")
            .expect("the arm ends")];
        assert!(
            arm.contains("m.due = "),
            "the failed-resolve path returns without moving `due`, so it is retried \
             at the 50 ms floor — and a failed resolve caches nothing, so each retry \
             is another rm/mkdir, rsync and `docker compose config` on the server"
        );
    }

    #[test]
    fn one_round_answers_link_stack_and_ownership() {
        let text = "{\"com.docker.compose.project\":\"app-9f2\",\"com.docker.compose.project.config_files\":\"/home/dev/.ulak/workspaces/alice/a/proj/compose.yaml\",\"com.docker.compose.project.working_dir\":\"/home/dev/.ulak/workspaces/alice/a/proj\"}\n\
                    {\"com.docker.compose.project\":\"other-project\",\"com.docker.compose.project.config_files\":\"/home/dev/.ulak/workspaces/alice/b/proj/compose.yaml\",\"com.docker.compose.project.working_dir\":\"/home/dev/.ulak/workspaces/alice/b/proj\"}\n\
                    {\"com.docker.compose.project\":\"app-9f2\",\"com.docker.compose.project.config_files\":\"/home/dev/.ulak/workspaces/alice/a/proj/compose.yaml\",\"com.docker.compose.project.working_dir\":\"/home/dev/.ulak/workspaces/alice/a/proj\"}\n\
                    ==ULAK:manifest aaa==\n\
                    {\"version\":1,\"uuid\":\"U-1\",\"identity\":\"app-9f2\"}\n\
                    \n\
                    ==ULAK:manifest bbb==\n\
                    \n";
        let s = parse_probe(text);
        assert!(s.engine);
        assert_eq!(
            s.containers.keys().cloned().collect::<BTreeSet<_>>(),
            ["app-9f2", "other-project"]
                .iter()
                .map(|s| s.to_string())
                .collect::<BTreeSet<_>>()
        );
        assert_eq!(s.containers["app-9f2"].len(), 2);
        assert!(s.labels_readable);
        assert_eq!(s.manifests.get("aaa").map(String::as_str), Some("U-1"));
        assert!(!s.manifests.contains_key("bbb"));
    }

    #[test]
    fn a_busy_port_names_the_remap_that_would_bring_it_home() {
        let tunnel = |local, remote| forward::Tunnel {
            local_port: local,
            connect_ip: "127.0.0.1".into(),
            remote_port: remote,
            service: "db".into(),
        };
        assert_eq!(
            blocked_hint(&tunnel(5432, 5432)),
            "; or bring it home elsewhere: [forward] remap = { \"5432\" = 15432 }"
        );
        assert!(
            blocked_hint(&tunnel(60000, 60000)).contains("\"60000\" = <a free local port>"),
            "a suggestion past 65535 would be refused by the config it suggests"
        );
        let extra = forward::Tunnel {
            service: String::new(),
            ..tunnel(8080, 8080)
        };
        assert_eq!(
            blocked_hint(&extra),
            "; or bring it home elsewhere: [forward] extra = [\"18080:8080\"]",
            "an extra is moved in the list that named it, not through a remap"
        );
        let moved = blocked_hint(&forward::Tunnel {
            service: String::new(),
            ..tunnel(18080, 8080)
        });
        assert!(
            moved.contains("local port chosen for server port 8080")
                && moved.contains("pick another in [forward] extra")
                && !moved.contains("18080:8080"),
            "an extra that already chose 18080 is not told to choose 18080: {moved}"
        );
        let remapped = blocked_hint(&tunnel(15432, 5432));
        assert!(
            remapped.contains("server port 5432's remapped local port")
                && remapped.contains("pick another in [forward] remap"),
            "{remapped}"
        );
    }

    #[test]
    fn the_tunnel_plan_reads_the_forward_settings_from_the_job_it_was_handed() {
        let mine = include_str!("service.rs");
        let at = mine.find("    fn tunnel(&mut self").expect("tunnel exists");
        let body = &mine[at..][..mine[at..].find("\n    }\n").expect("tunnel ends")];
        assert!(
            body.contains("forward::plan(fp, &doctor, &m.project.config.forward)"),
            "the plan must take the [forward] settings of the project `take` just installed"
        );
        let plan = body.find("forward::plan(").expect("plan");
        let covers = body.find("open.covers(&plan.wanted)").expect("covers");
        assert!(plan < covers, "the comparison must see the remapped plan");
        assert!(
            body.contains("changed = true") && body.contains("the ports to forward changed"),
            "a set rebuilt for a new plan is a change, not \"the tunnels stopped\""
        );
        let reverse = body
            .find("tend_reverse(ssh, id, m, plan.reverse)")
            .expect("the reverse tunnels follow the same plan");
        let local = body.find("let local = 'local: {").expect("the local set");
        assert!(plan < local && local < reverse);
        assert!(
            !body[local..reverse].contains("return "),
            "a return between the plan and the reverse tunnels skips them"
        );
    }

    #[test]
    fn an_open_tunnel_for_a_service_nobody_started_is_stamped_not_dressed_up() {
        let mut tunnels = vec![
            crate::intent::TunnelState {
                port: 18082,
                service: "started".into(),
                open: true,
                service_running: None,
                remote_port: None,
            },
            crate::intent::TunnelState {
                port: 18083,
                service: "later".into(),
                open: true,
                service_running: None,
                remote_port: None,
            },
            crate::intent::TunnelState {
                port: 5432,
                service: "started".into(),
                open: false,
                service_running: None,
                remote_port: None,
            },
        ];
        let running: BTreeSet<String> = ["started".to_string()].into();
        mark_service_running(&mut tunnels, &running);
        assert_eq!(tunnels[0].service_running, Some(true));
        assert_eq!(
            tunnels[1].service_running,
            Some(false),
            "the never-started service's port must say nobody is behind it"
        );
        assert!(tunnels[0].open && tunnels[1].open && !tunnels[2].open);
        assert_eq!(tunnels[2].service_running, Some(true));
    }

    #[test]
    fn an_extra_port_is_not_stamped_with_a_service_nobody_named() {
        let mut tunnels = vec![
            crate::intent::TunnelState {
                port: 8080,
                service: String::new(),
                open: true,
                service_running: None,
                remote_port: Some(8080),
            },
            crate::intent::TunnelState {
                port: 3000,
                service: "web".into(),
                open: true,
                service_running: None,
                remote_port: None,
            },
        ];
        let running: BTreeSet<String> = ["web".to_string()].into();
        mark_service_running(&mut tunnels, &running);
        assert_eq!(tunnels[0].service_running, None);
        assert_eq!(tunnels[1].service_running, Some(true));
    }

    #[test]
    fn a_dead_engine_is_not_an_empty_server() {
        let s = parse_probe("ULAK_NO_ENGINE\n");
        assert!(!s.engine);
        assert!(s.containers.is_empty());
    }

    #[test]
    fn an_unreadable_container_label_blocks_the_probe() {
        let s = parse_probe("not-json\n");
        assert!(!s.labels_readable);
        assert!(s.containers.is_empty());
    }

    #[test]
    fn asking_about_a_workspace_does_not_create_one() {
        let unknown = format!("no-such-workspace-{}", std::process::id());
        assert!(crate::invocation::recorded_uuid(&unknown).is_none());
        let path = intent::workspace_dir_path(&unknown).expect("a state dir");
        assert!(
            !path.exists(),
            "asking about {unknown} created {}",
            path.display()
        );
    }

    #[test]
    fn a_workspace_without_a_recorded_uuid_is_never_called_foreign() {
        let unknown = format!("no-such-workspace-{}", std::process::id());
        assert!(mismatch(&unknown, Some(&"U-1".to_string()), "srv", "ulak sync").is_none());
        assert!(mismatch(&unknown, None, "srv", "ulak sync").is_none());
    }

    #[test]
    fn the_backoff_ladder_climbs_and_then_plateaus() {
        assert!(BACKOFF.windows(2).all(|w| w[0] < w[1]), "{BACKOFF:?}");
        assert_eq!(BACKOFF[0], 2, "a woken laptop must not wait");
        assert!(
            Duration::from_secs(*BACKOFF.last().unwrap()) <= BLOCKED_EVERY,
            "the plateau must not be shorter than the last rung"
        );
    }

    #[test]
    fn only_a_real_suspend_tears_things_down() {
        let now = SystemTime::now();

        let mut last = now;
        assert_eq!(woke(&mut last), None);

        let mut last = now - Duration::from_secs(30);
        assert_eq!(woke(&mut last), Some(false));

        let mut last = now - Duration::from_secs(3600);
        assert_eq!(woke(&mut last), Some(true));

        let mut last = now + Duration::from_secs(600);
        assert_eq!(woke(&mut last), None);
    }

    /// A worker owns its stacks' tunnels, and a thread the process exits
    /// under closes nothing — measured, a `kill` left `ssh -N -L` holding
    /// the port under pid 1. So a stopping fleet hangs up on every worker
    /// and waits for it: an idle one ends on the hang-up rather than at its
    /// next five-second look, and one still inside a step is counted and
    /// not waited out, because launchd's SIGKILL is five seconds away.
    #[test]
    fn a_stopping_fleet_ends_its_workers_and_counts_the_ones_still_busy() {
        let tmp = tempfile::tempdir().unwrap();
        let ssh = Ssh::new_in("unused", &Default::default(), false, tmp.path()).unwrap();
        let (signals, _loop_rx) = channel::<Signal>();

        let mut fleet = Fleet::new(signals.clone());
        let (tx, handle) = spawn_worker("idle".into(), ssh.clone(), signals.clone());
        fleet.workers.insert(
            "idle".into(),
            Worker {
                tx,
                handle,
                ssh: ssh.clone(),
                jobs: Vec::new(),
            },
        );
        let started = Instant::now();
        assert_eq!(fleet.stop(Duration::from_secs(30)), 0);
        assert!(
            started.elapsed() < TICK * 4,
            "an idle worker sleeps five ticks; the hang-up has to wake it"
        );

        // A worker that is not reading its channel, as one inside a
        // transfer is not.
        let mut fleet = Fleet::new(signals);
        let (tx, rx) = channel::<Nudge>();
        let (release, held) = channel::<()>();
        let handle = std::thread::spawn(move || {
            let _unread = rx;
            let _ = held.recv();
        });
        fleet.workers.insert(
            "busy".into(),
            Worker {
                tx,
                handle,
                ssh,
                jobs: Vec::new(),
            },
        );
        assert_eq!(fleet.stop(Duration::from_millis(100)), 1);
        drop(release);

        // Pinned on the source, since the rest needs a signal and a
        // server (e2e_service sends one): the handler is in place before
        // the loop can open a tunnel, the stop message ends the loop, and
        // the fleet is stopped by returning — never by exiting under it.
        let mine = include_str!("service.rs");
        let at = mine.find("\npub fn run(").expect("the service loop");
        let body = &mine[at..][..mine[at..].find("\n}\n").expect("it ends")];
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("the service loop lost `{needle}`"))
        };
        assert!(at("stop_on_signals(") < at("Fleet::new("));
        assert!(at("Ok(Signal::Stop(") < at("fleet.stop(STOP_GRACE)"));
        assert!(at("fleet.stop(STOP_GRACE)") < at("forward::sweep_orphans();\n        ui::warn"));
        assert!(!body.contains("process::exit"));
        // A killed service is revived by its unit only on a failing exit.
        assert!(at("fleet.stop(STOP_GRACE)") < at("Ok(signal_exit(stopped_by))"));
        let failing = |n| format!("{:?}", signal_exit(n)) != format!("{:?}", ExitCode::SUCCESS);
        assert!(failing(signal_hook::consts::SIGTERM) && failing(signal_hook::consts::SIGINT));
        assert!(STOP_GRACE < Duration::from_secs(5), "launchd's SIGKILL");
    }

    #[test]
    fn a_key_the_server_will_not_take_becomes_a_sentence_not_a_silence() {
        let measured = "Permission denied, please try again.\n\
                        Permission denied, please try again.\n\
                        dev@203.0.113.10: Permission denied (publickey,password).\n";
        let said = ssh_trouble("my-server", measured).expect("this must never be silent");
        assert!(said.contains("my-server"), "{said}");
        assert!(
            said.contains("ssh-add"),
            "the sentence has to carry the way out: {said}"
        );
        assert!(
            said.contains("no terminal"),
            "and why the service could not just ask: {said}"
        );

        // An ordinary unreachable server says nothing special, and must
        // not be dressed up as an authentication problem.
        assert!(
            ssh_trouble(
                "my-server",
                "ssh: connect to host my-server port 22: Operation timed out\n"
            )
            .is_none()
        );
        assert!(ssh_trouble("my-server", "").is_none());
    }

    /// Measured with OpenSSH_10.3p1 against the test server, `BatchMode=yes`
    /// and a scratch `UserKnownHostsFile`: an EMPTY file leaves one line of
    /// stderr, and a file holding a different key for that address leaves
    /// the banner and then the same line. A server with no entry has nothing
    /// for `ssh-keygen -R` to remove, so it must not be told to; and neither
    /// sentence may offer to stop checking host keys (ssh.rs refuses that).
    #[test]
    fn an_unknown_host_and_a_changed_host_key_each_get_their_own_next_step() {
        let unknown = "Host key verification failed.\n";
        let changed = "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
                       @    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n\
                       @@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@\n\
                       IT IS POSSIBLE THAT SOMEONE IS DOING SOMETHING NASTY!\n\
                       Offending ED25519 key in /tmp/known_hosts:1\n\
                       Host key for 203.0.113.10 has changed and you have requested strict checking.\n\
                       Host key verification failed.\n";

        let said = ssh_trouble("my-server", unknown).expect("an unknown host must be named");
        assert!(said.contains("no host key in known_hosts"), "{said}");
        assert!(said.contains("ssh my-server true"), "{said}");
        assert!(said.contains("ULAK_KNOWN_HOSTS"), "{said}");
        assert!(
            !said.contains("ssh-keygen") && !said.contains("different host key"),
            "nothing is there to remove: {said}"
        );

        // A rebuilt server is a different problem with a different fix.
        let said = ssh_trouble("my-server", changed).expect("a changed host key must be named");
        assert!(said.contains("different host key"), "{said}");
        assert!(said.contains("ssh-keygen -R my-server"), "{said}");

        for said in [
            ssh_trouble("my-server", unknown),
            ssh_trouble("my-server", changed),
        ] {
            let said = said.unwrap_or_default();
            assert!(!said.contains("StrictHostKeyChecking"), "{said}");
        }
    }

    #[test]
    fn event_triage_is_a_prefix_match_on_both_sides() {
        let w = Watch {
            dirs: vec!["/p/app".into(), "/p/shared".into()],
            excluded: vec!["/p/app/node_modules".into(), "/p/app/.git".into()],
        };
        assert!(w.covers(Path::new("/p/app/src/main.py")));
        assert!(w.covers(Path::new("/p/shared/x.env")));
        assert!(!w.covers(Path::new("/p/app/node_modules/x/y.js")));
        assert!(!w.covers(Path::new("/p/app/.git/objects/ab")));
        assert!(!w.covers(Path::new("/p/other-repo/file")));
    }

    #[test]
    fn protected_churn_is_filtered_without_hiding_a_named_sibling() {
        let watch = Watch {
            dirs: vec!["/p".into()],
            excluded: protected_subtrees(Path::new("/p"), &["./logs/".into()]),
        };
        assert!(!watch.covers(Path::new("/p/logs/output.txt")));
        assert!(!watch.covers(Path::new("/p/logs")));
        assert!(watch.covers(Path::new("/p/logs2/output.txt")));
        assert!(watch.covers(Path::new("/p/src/main.rs")));
    }

    fn root(tail: &[&str]) -> String {
        format!("ulak {} shop", tail.join(" "))
    }

    const OVER: sync::Unapplied = sync::Unapplied::OverBudget;

    /// A reconcile that held files is a success with trouble: the note
    /// names the count, the first files and what settles them, and a
    /// clean reconcile clears it.
    #[test]
    fn a_held_conflict_becomes_the_stacks_note_and_a_clean_reconcile_clears_it() {
        let conflicts: Vec<String> = ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"]
            .map(String::from)
            .to_vec();
        let note = reconcile_trouble(&conflicts, 0, OVER, root).expect("a conflict is trouble");
        assert!(
            note.starts_with("sync conflict in 5 file(s): a.rs, b.rs, c.rs and 2 more"),
            "{note}"
        );
        assert!(
            note.contains("make the local and server copies agree")
                && note.ends_with("then: ulak sync shop"),
            "a bare sync holds the file again, so the step that settles it comes first: {note}"
        );
        assert!(
            !note.starts_with(STACK_DOWN),
            "`up` must not swallow it as the stopped-stack note"
        );
        let one = reconcile_trouble(&["only.rs".to_string()], 0, OVER, root).unwrap();
        assert!(
            one.starts_with("sync conflict in 1 file(s): only.rs — "),
            "{one}"
        );

        assert_eq!(reconcile_trouble(&[], 0, OVER, root), None);
        let pending = reconcile_trouble(&[], 2, OVER, root).unwrap();
        assert!(
            pending.starts_with("2 file(s) the project no longer has")
                && pending.ends_with("ulak sync --max-delete=2 shop"),
            "{pending}"
        );
        let both = reconcile_trouble(&conflicts[..1], 2, OVER, root).unwrap();
        assert!(
            both.starts_with("sync conflict in 1 file(s): a.rs")
                && both.contains("; also 2 file(s) the project no longer has"),
            "neither fact hides the other: {both}"
        );
    }

    /// Files the server kept are not over any budget, and a larger budget
    /// runs the same removal to the same end: measured, the service named
    /// `--max-delete=2` for two files the server's `rm` refused under a
    /// budget of 25, and running it removed neither. The note says what
    /// holds them and names steps that can end it, never the budget.
    #[test]
    fn files_the_server_kept_are_not_sent_to_the_deletion_budget() {
        let kept = reconcile_trouble(&[], 2, sync::Unapplied::Kept, root).unwrap();
        assert!(
            kept.starts_with("2 file(s) the project no longer has are still on the server"),
            "{kept}"
        );
        assert!(!kept.contains("--max-delete"), "{kept}");
        assert!(!kept.contains("(over the deletion budget)"), "{kept}");
        assert!(
            kept.contains("list them: ulak sync --dry-run shop"),
            "{kept}"
        );
        assert!(kept.contains("run: ulak sync shop"), "{kept}");
        assert!(kept.contains("[sync] protect"), "{kept}");

        let over = reconcile_trouble(&[], 40, OVER, root).unwrap();
        assert_eq!(
            over,
            "40 file(s) the project no longer has are still on the server (over the deletion budget) — clear them when ready: ulak sync --max-delete=40 shop"
        );
    }

    #[test]
    fn read_only_access_events_are_ignored_while_writes_and_mutations_pass() {
        use notify_debouncer_full::notify::EventKind;
        use notify_debouncer_full::notify::event::{
            AccessKind, AccessMode, CreateKind, ModifyKind, RemoveKind,
        };

        assert!(is_read_only_event(&EventKind::Access(AccessKind::Any)));
        assert!(is_read_only_event(&EventKind::Access(AccessKind::Read)));
        assert!(is_read_only_event(&EventKind::Access(AccessKind::Open(
            AccessMode::Any
        ))));
        assert!(is_read_only_event(&EventKind::Access(AccessKind::Open(
            AccessMode::Read
        ))));
        assert!(is_read_only_event(&EventKind::Access(AccessKind::Close(
            AccessMode::Read
        ))));
        assert!(is_read_only_event(&EventKind::Access(AccessKind::Close(
            AccessMode::Any
        ))));

        assert!(!is_read_only_event(&EventKind::Access(AccessKind::Close(
            AccessMode::Write
        ))));
        assert!(!is_read_only_event(&EventKind::Modify(ModifyKind::Any)));
        assert!(!is_read_only_event(&EventKind::Create(CreateKind::File)));
        assert!(!is_read_only_event(&EventKind::Remove(RemoveKind::File)));
    }
}
