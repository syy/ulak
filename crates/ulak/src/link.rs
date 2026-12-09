//! Remote commands as `direct-streamlocal` channels of one ssh master to `link.py`;
//! sshd's MaxSessions counts sessions, not these channels.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, ErrorKind, IsTerminal, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;

use crate::proc;
use crate::ssh::sh_quote;
use crate::ui::{self, fail};

const HELPER: &str = include_str!("link.py");

pub const SUBCOMMAND: &str = "__link";

const PROTOCOL: u64 = 1;

const GREETING: Duration = Duration::from_secs(10);

const START: Duration = Duration::from_secs(30);

const SPOKEN: Duration = Duration::from_secs(5);

const OFF_FOR: Duration = Duration::from_secs(600);

const QUEUE: Duration = Duration::from_secs(45);

const ENDING: Duration = Duration::from_secs(10);

const ECHO: Duration = Duration::from_millis(500);

const CHUNK: usize = 1 << 16;
const MAX_FRAME: u32 = 1 << 24;

const HELLO: u8 = b'H';
const OPEN: u8 = b'O';
const STDIN: u8 = b'0';
const STDOUT: u8 = b'1';
const STDERR: u8 = b'2';
const SIGNAL: u8 = b'K';
const WINDOW: u8 = b'W';
const EXIT: u8 = b'X';
const FAILED: u8 = b'F';

pub fn program() -> Option<PathBuf> {
    // A unit test's own binary is the test harness, not ulak.
    if cfg!(test) {
        return None;
    }
    static STARTED: std::sync::OnceLock<Option<(PathBuf, Stamp)>> = std::sync::OnceLock::new();
    let (exe, stamp) = STARTED
        .get_or_init(|| {
            let exe = std::env::current_exe().ok()?;
            let stamp = stamp_of(&exe)?;
            Some((exe, stamp))
        })
        .as_ref()?;
    if stamp_of(exe).as_ref() == Some(stamp) {
        Some(exe.clone())
    } else if cfg!(target_os = "linux") {
        Some(PathBuf::from("/proc/self/exe"))
    } else {
        None
    }
}

type Stamp = (u64, u64, i64, i64);

fn stamp_of(path: &Path) -> Option<Stamp> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).ok()?;
    Some((m.dev(), m.ino(), m.mtime(), m.mtime_nsec()))
}

fn version() -> String {
    crate::hashid::fnv1a128_hex(HELPER.as_bytes())[..16].to_string()
}

fn write_frame(out: &mut impl Write, kind: u8, payload: &[u8]) -> io::Result<()> {
    let size = u32::try_from(payload.len())
        .ok()
        .filter(|size| *size <= MAX_FRAME)
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "a frame too large to send"))?;
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(kind);
    frame.extend_from_slice(&size.to_be_bytes());
    frame.extend_from_slice(payload);
    out.write_all(&frame)
}

fn read_frame(input: &mut impl Read) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut head = [0u8; 5];
    let mut got = 0;
    while got < head.len() {
        match input.read(&mut head[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
            Ok(n) => got += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let size = u32::from_be_bytes([head[1], head[2], head[3], head[4]]);
    if size > MAX_FRAME {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "a frame larger than the link allows",
        ));
    }
    let mut payload = vec![0u8; size as usize];
    input.read_exact(&mut payload)?;
    Ok(Some((head[0], payload)))
}

const WITH_VALUE: &[u8] = b"BbcDEeFIiJLlmOoPpQRSWw";
const CARRIED_VALUE: &[u8] = b"BbcFIiJlmoPpS";
const CARRIED_FLAG: &[u8] = b"46aCkqTtnxy";

const SESSION_KEYWORDS: &[&str] = &[
    "dynamicforward",
    "forkafterauthentication",
    "forwardagent",
    "forwardx11",
    "forwardx11trusted",
    "localforward",
    "remotecommand",
    "remoteforward",
    "requesttty",
    "sendenv",
    "sessiontype",
    "setenv",
    "stdinnull",
    "tunnel",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tty {
    No,
    Ask,
    Force,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Plan {
    connection: Vec<String>,
    control: String,
    dest: String,
    line: String,
    tty: Tty,
    stdin_null: bool,
}

impl Plan {
    fn of(args: &[String]) -> Option<Plan> {
        let mut connection = Vec::new();
        let mut control = None;
        let mut master = None;
        let mut tty = Tty::No;
        let mut stdin_null = false;
        let mut i = 0;
        while i < args.len() {
            let arg = &args[i];
            if arg == "--" {
                i += 1;
                break;
            }
            let Some(letters) = arg.strip_prefix('-').filter(|l| !l.is_empty()) else {
                break;
            };
            for (at, letter) in letters.bytes().enumerate() {
                if WITH_VALUE.contains(&letter) {
                    if !CARRIED_VALUE.contains(&letter) {
                        return None;
                    }
                    let value = if at + 1 < letters.len() {
                        letters[at + 1..].to_string()
                    } else {
                        i += 1;
                        args.get(i)?.clone()
                    };
                    match letter {
                        b'o' => {
                            let (key, val) = option_pair(&value);
                            if SESSION_KEYWORDS.contains(&key.as_str()) {
                                return None;
                            }
                            match key.as_str() {
                                "controlpath" => control = Some(val),
                                "controlmaster" => master = Some(val.to_ascii_lowercase()),
                                _ => {}
                            }
                        }
                        b'S' => control = Some(value.clone()),
                        _ => {}
                    }
                    connection.push(format!("-{}", letter as char));
                    connection.push(value);
                    break;
                }
                if !CARRIED_FLAG.contains(&letter) {
                    return None;
                }
                // ssh's rules: the last of -t/-T wins, and a second -t forces a pty.
                match letter {
                    b't' => {
                        tty = if tty == Tty::Ask {
                            Tty::Force
                        } else {
                            Tty::Ask
                        }
                    }
                    b'T' => tty = Tty::No,
                    b'n' => stdin_null = true,
                    other => connection.push(format!("-{}", other as char)),
                }
            }
            i += 1;
        }
        let dest = args.get(i)?.clone();
        let words = &args[i + 1..];
        if words.is_empty() || dest.starts_with('-') {
            return None;
        }
        let control = control.filter(|c| !c.is_empty() && c != "none")?;
        if master.as_deref() == Some("no") {
            return None;
        }
        Some(Plan {
            connection,
            control,
            dest,
            line: words.join(" "),
            tty,
            stdin_null,
        })
    }
}

#[cfg(test)]
pub(crate) fn carries(args: &[String]) -> bool {
    Plan::of(args).is_some()
}

fn option_pair(value: &str) -> (String, String) {
    let (key, val) = match value.find(['=', ' ', '\t']) {
        Some(at) => (
            &value[..at],
            value[at + 1..].trim_start_matches(['=', ' ', '\t']),
        ),
        None => (value, ""),
    };
    (key.to_ascii_lowercase(), val.to_string())
}

struct Place {
    socket: PathBuf,
    lock: PathBuf,
    off: PathBuf,
}

impl Place {
    fn of(control: &str) -> Place {
        let base = format!("{control}-l{}", &version()[..8]);
        Place {
            socket: PathBuf::from(&base),
            lock: PathBuf::from(format!("{base}.lock")),
            off: PathBuf::from(format!("{base}.off")),
        }
    }

    fn off_reason(&self) -> Option<String> {
        let age = std::fs::metadata(&self.off)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())?;
        (age < OFF_FOR).then(|| std::fs::read_to_string(&self.off).unwrap_or_default())
    }

    fn turn_off(&self, why: &str) {
        let _ = crate::ledger::write_atomic(&self.off, why.as_bytes());
    }
}

pub fn state(control: &str) -> Option<Result<(), String>> {
    let place = Place::of(control);
    if let Some(why) = place.off_reason() {
        return Some(Err(why));
    }
    match greet(&place.socket, GREETING) {
        Ok(_) | Err(Fault::Full) => Some(Ok(())),
        Err(_) => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Fault {
    Absent,
    Refused,
    Silent,
    Garbled,
    Full,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Hello {
    v: u64,
    full: bool,
}

fn greet(socket: &Path, wait: Duration) -> Result<UnixStream, Fault> {
    let mut stream = UnixStream::connect(socket).map_err(|_| Fault::Absent)?;
    stream
        .set_read_timeout(Some(wait))
        .map_err(|_| Fault::Absent)?;
    match read_frame(&mut stream) {
        Ok(Some((HELLO, payload))) => {
            let hello: Hello = serde_json::from_slice(&payload).map_err(|_| Fault::Garbled)?;
            if hello.v != PROTOCOL {
                return Err(Fault::Garbled);
            }
            if hello.full {
                return Err(Fault::Full);
            }
            stream.set_read_timeout(None).map_err(|_| Fault::Absent)?;
            Ok(stream)
        }
        Ok(Some(_)) => Err(Fault::Garbled),
        Ok(None) => Err(Fault::Refused),
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
            Err(Fault::Silent)
        }
        Err(_) => Err(Fault::Refused),
    }
}

enum Route {
    Link(UnixStream),
    Ssh,
    LoggedOut,
    Gone,
}

fn connect(plan: &Plan, parent: u32) -> Route {
    let place = Place::of(&plan.control);
    if place.off_reason().is_some() {
        return Route::Ssh;
    }
    match greet(&place.socket, GREETING) {
        Ok(stream) => return Route::Link(stream),
        Err(Fault::Garbled) => {
            place.turn_off("something other than Ulak's link helper answers its socket");
            return Route::Ssh;
        }
        Err(Fault::Full) => return Route::Ssh,
        Err(Fault::Silent) => {
            if !master_answers(plan) {
                retire(plan);
            }
        }
        Err(Fault::Absent | Fault::Refused) => {}
    }
    bring_up(plan, &place, parent)
}

fn bring_up(plan: &Plan, place: &Place, parent: u32) -> Route {
    let Some(_queue) = Queue::join(&place.lock, parent) else {
        return if caller_gone(parent) {
            Route::Gone
        } else {
            Route::Ssh
        };
    };
    let mut fault = match greet(&place.socket, GREETING) {
        Ok(stream) => return Route::Link(stream),
        Err(fault) => fault,
    };
    if matches!(fault, Fault::Garbled | Fault::Full) || place.off_reason().is_some() {
        return Route::Ssh;
    }
    let mut forwarded = false;
    // Twice at most: a helper `start` found may give up its socket before the first channel,
    // which looks exactly like a server that refuses the forward.
    let mut tries = 0;
    let mut logged_in_again = false;
    while tries < 2 {
        let remote = match start_helper(plan, place) {
            Ok(Helper::At(remote)) => remote,
            Ok(Helper::Stale) if !logged_in_again => {
                step_aside(plan, place);
                logged_in_again = true;
                fault = Fault::Absent;
                forwarded = false;
                continue;
            }
            Ok(Helper::Stale) => return Route::Ssh,
            Err(route) => return route,
        };
        tries += 1;
        if fault == Fault::Absent && !forwarded {
            // A master that exited leaves its socket file; a new forward cannot bind over it.
            if UnixStream::connect(&place.socket)
                .is_err_and(|e| e.kind() == ErrorKind::ConnectionRefused)
            {
                let _ = std::fs::remove_file(&place.socket);
            }
            if forward(plan, place, &remote).is_none() {
                return Route::Ssh;
            }
            forwarded = true;
        }
        match greet(&place.socket, GREETING) {
            Ok(stream) => return Route::Link(stream),
            Err(Fault::Refused) => {}
            Err(_) => return Route::Ssh,
        }
    }
    place.turn_off(if forwarded {
        "the server refuses to forward to a unix socket (sshd_config: AllowStreamLocalForwarding)"
    } else {
        "the shared connection's forward leads to no link helper"
    });
    Route::Ssh
}

fn caller_gone(parent: u32) -> bool {
    parent != 1 && std::os::unix::process::parent_id() != parent
}

struct Queue(File);

impl Queue {
    fn join(path: &Path, parent: u32) -> Option<Queue> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(path)
            .ok()?;
        let until = Instant::now() + QUEUE;
        loop {
            match file.try_lock() {
                Ok(()) => return Some(Queue(file)),
                Err(std::fs::TryLockError::WouldBlock)
                    if Instant::now() < until && !caller_gone(parent) =>
                {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => return None,
            }
        }
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

enum Helper {
    At(String),
    Stale,
}

fn start_helper(plan: &Plan, place: &Place) -> Result<Helper, Route> {
    let mut cmd = Command::new("ssh");
    cmd.args(&plan.connection)
        .arg("--")
        .arg(&plan.dest)
        .arg(start_line());
    let master = UnixStream::connect(&plan.control).is_ok();
    let started = if master {
        proc::run_bounded(&mut cmd, Some(HELPER.as_bytes().to_vec()), START)
            .ok()
            .map(|out| (out.stdout, out.status.code(), out.timed_out))
    } else {
        log_in(&mut cmd, &plan.control)
    };
    let Some((stdout, code, timed_out)) = started else {
        return Err(Route::Ssh);
    };
    crate::audit::record_command_in("link", "ssh-link", &cmd, code);
    let logged_in = master || UnixStream::connect(&plan.control).is_ok();
    match helper_answer(&stdout, code, timed_out, logged_in) {
        Started::Ready(path) => Ok(Helper::At(path)),
        Started::Stale => Ok(Helper::Stale),
        Started::Never(why) => {
            place.turn_off(&why);
            Err(Route::Ssh)
        }
        Started::NotNow => Err(Route::Ssh),
        Started::LoggedOut => Err(Route::LoggedOut),
    }
}

fn log_in(cmd: &mut Command, control: &str) -> Option<(Vec<u8>, Option<i32>, bool)> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = cmd.spawn().ok()?;
    let mut sink = child.stdin.take()?;
    std::thread::spawn(move || {
        let _ = sink.write_all(HELPER.as_bytes());
    });
    let mut pipe = child.stdout.take()?;
    let (tx, said) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = pipe.read_to_end(&mut out);
        let _ = tx.send(out);
    });
    let status = loop {
        if let Some(status) = proc::wait_for(&mut child, Duration::from_millis(100)).ok()? {
            break Some(status);
        }
        if UnixStream::connect(control).is_ok() {
            break proc::wait_for(&mut child, START).ok()?;
        }
    };
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        return Some((Vec::new(), None, true));
    };
    let stdout = said.recv_timeout(SPOKEN).unwrap_or_default();
    Some((stdout, status.code(), false))
}

fn start_line() -> String {
    format!(
        "python3 -c {} start link-{} {}",
        sh_quote(&format!(
            "import sys;exec(sys.stdin.buffer.read({}))",
            HELPER.len()
        )),
        version(),
        crate::ssh::CONTROL_PERSIST,
    )
}

#[derive(Debug, PartialEq, Eq)]
enum Started {
    Ready(String),
    Stale,
    Never(String),
    NotNow,
    LoggedOut,
}

fn helper_answer(stdout: &[u8], code: Option<i32>, timed_out: bool, logged_in: bool) -> Started {
    for line in stdout.split(|b| *b == b'\n') {
        if let Some(path) = line.strip_prefix(b"ulak-link ready ") {
            let Ok(path) = std::str::from_utf8(path) else {
                return Started::Never("the helper's socket path is not UTF-8".into());
            };
            // `-L local:remote` splits on the colon.
            if !path.starts_with('/') || path.contains([':', ' ', '\t']) {
                return Started::Never(format!(
                    "the helper's socket path cannot be forwarded: {path}"
                ));
            }
            return Started::Ready(path.to_string());
        }
        if line == b"ulak-link stale" {
            return Started::Stale;
        }
        if let Some(why) = line.strip_prefix(b"ulak-link refused: ") {
            return Started::Never(String::from_utf8_lossy(why).into_owned());
        }
    }
    if timed_out {
        return Started::NotNow;
    }
    match code {
        Some(127) => Started::Never("the server has no python3".into()),
        Some(255) | None if !logged_in => Started::LoggedOut,
        Some(255) | None => Started::NotNow,
        Some(_) => Started::Never("the server's python3 could not start the link helper".into()),
    }
}

fn forward(plan: &Plan, place: &Place, remote: &str) -> Option<()> {
    let local = place.socket.to_str()?;
    if local.contains(':') {
        place.turn_off("the ssh control directory's path has a colon, which -L cannot carry");
        return None;
    }
    let mut cmd = Command::new("ssh");
    cmd.arg("-o")
        .arg(format!("ControlPath={}", plan.control))
        .args(["-O", "forward", "-L"])
        .arg(format!("{local}:{remote}"))
        .arg("--")
        .arg(&plan.dest);
    let out = proc::run_bounded(&mut cmd, None, proc::PROBE).ok()?;
    crate::audit::record_command_in("link", "ssh-link", &cmd, out.status.code());
    if out.timed_out || out.status.success() {
        return (!out.timed_out).then_some(());
    }
    // "forwarding request failed" is the master's refusal; a master that is gone says
    // `Control socket connect(…)`, and the next one may accept.
    let said = String::from_utf8_lossy(&out.stderr);
    if said.contains("forwarding request failed") {
        place.turn_off(&format!(
            "the shared connection refused the forward: {}",
            said.lines().next().unwrap_or_default()
        ));
    }
    None
}

fn master_answers(plan: &Plan) -> bool {
    let mut cmd = Command::new("ssh");
    cmd.args(&plan.connection)
        .arg("--")
        .arg(&plan.dest)
        .arg("true");
    let code = proc::run_bounded(&mut cmd, None, proc::SCRIPT)
        .ok()
        .and_then(|out| (!out.timed_out).then_some(out.status.code()).flatten());
    crate::audit::record_command_in("link", "ssh-link", &cmd, code);
    code == Some(0)
}

fn retire(plan: &Plan) {
    tell_master(plan, "exit");
}

fn step_aside(plan: &Plan, place: &Place) {
    // A stopped master keeps its forward bound until it leaves, so the socket name must go.
    tell_master(plan, "stop");
    let _ = std::fs::remove_file(&place.socket);
}

fn tell_master(plan: &Plan, order: &str) {
    let mut cmd = Command::new("ssh");
    cmd.arg("-o")
        .arg(format!("ControlPath={}", plan.control))
        .args(["-O", order, "--"])
        .arg(&plan.dest);
    let code = proc::run_bounded(&mut cmd, None, proc::PROBE)
        .ok()
        .and_then(|b| b.status.code());
    crate::audit::record_command_in("link", "ssh-link", &cmd, code);
}

#[derive(Debug, PartialEq, Eq)]
enum Ending {
    Code(u8),
    Signal(String, i32),
    Lost,
    Failed(String),
    Unread,
}

impl Ending {
    fn code(&self) -> u8 {
        match self {
            Ending::Code(code) => *code,
            // 128 + n by THIS machine's number for the name: SIGUSR1 is 10 on Linux, 30 on macOS.
            Ending::Signal(name, there) => {
                crate::docker::signal_code(signal_number(name).unwrap_or(*there))
            }
            Ending::Lost => 255,
            // Not 255: `run_script` would retire the master and every command on it.
            Ending::Failed(_) => 126,
            Ending::Unread => crate::docker::signal_code(libc::SIGPIPE),
        }
    }
}

fn signal_number(name: &str) -> Option<i32> {
    let number = match name {
        "HUP" => libc::SIGHUP,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "ILL" => libc::SIGILL,
        "TRAP" => libc::SIGTRAP,
        "ABRT" => libc::SIGABRT,
        "BUS" => libc::SIGBUS,
        "FPE" => libc::SIGFPE,
        "KILL" => libc::SIGKILL,
        "USR1" => libc::SIGUSR1,
        "SEGV" => libc::SIGSEGV,
        "USR2" => libc::SIGUSR2,
        "PIPE" => libc::SIGPIPE,
        "ALRM" => libc::SIGALRM,
        "TERM" => libc::SIGTERM,
        "XCPU" => libc::SIGXCPU,
        "XFSZ" => libc::SIGXFSZ,
        "VTALRM" => libc::SIGVTALRM,
        "PROF" => libc::SIGPROF,
        "SYS" => libc::SIGSYS,
        _ => return None,
    };
    Some(number)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Exit {
    code: Option<i64>,
    signal: Option<String>,
    number: i32,
}

fn request(line: &str, pty: Option<(u16, u16, String)>) -> Vec<u8> {
    let mut value = serde_json::json!({ "sh": line });
    if let Some((rows, cols, term)) = pty {
        value["pty"] = serde_json::json!({ "rows": rows, "cols": cols, "term": term });
    }
    value.to_string().into_bytes()
}

#[derive(Clone)]
struct Speaker {
    stream: Arc<Mutex<UnixStream>>,
    plug: Arc<UnixStream>,
}

impl Speaker {
    fn new(stream: &UnixStream) -> io::Result<Speaker> {
        Ok(Speaker {
            stream: Arc::new(Mutex::new(stream.try_clone()?)),
            plug: Arc::new(stream.try_clone()?),
        })
    }

    fn say(&self, kind: u8, payload: &[u8]) -> io::Result<()> {
        let mut stream = self.stream.lock().unwrap_or_else(PoisonError::into_inner);
        write_frame(&mut *stream, kind, payload)
    }

    fn hang_up(&self) {
        let _ = self.plug.shutdown(std::net::Shutdown::Both);
    }
}

fn feed(mut input: impl Read, speaker: &Speaker) {
    let mut buf = vec![0u8; CHUNK];
    loop {
        match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if speaker.say(STDIN, &buf[..n]).is_err() {
                    return;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let _ = speaker.say(STDIN, &[]);
}

fn drain(stream: &mut UnixStream, out: &mut impl Write, err: &mut impl Write) -> Ending {
    loop {
        match read_frame(stream) {
            Ok(Some((STDOUT, bytes))) => {
                if out.write_all(&bytes).and_then(|()| out.flush()).is_err() {
                    return Ending::Unread;
                }
            }
            Ok(Some((STDERR, bytes))) => {
                let _ = err.write_all(&bytes).and_then(|()| err.flush());
            }
            Ok(Some((EXIT, payload))) => {
                let exit: Exit = serde_json::from_slice(&payload).unwrap_or_default();
                return match (exit.code, exit.signal) {
                    (Some(code), _) => Ending::Code(u8::try_from(code).unwrap_or(255)),
                    (None, Some(name)) => Ending::Signal(name, exit.number),
                    (None, None) => Ending::Lost,
                };
            }
            Ok(Some((FAILED, payload))) => {
                return Ending::Failed(String::from_utf8_lossy(&payload).into_owned());
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return Ending::Lost,
        }
    }
}

fn exchange(
    stream: UnixStream,
    line: &str,
    pty: Option<(u16, u16, String)>,
    input: Option<Box<dyn Read + Send>>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<(Ending, Speaker)> {
    let speaker = Speaker::new(&stream)?;
    let mut reader = stream;
    speaker.say(OPEN, &request(line, pty))?;
    match input {
        Some(input) => {
            let speaker = speaker.clone();
            std::thread::spawn(move || feed(input, &speaker));
        }
        None => speaker.say(STDIN, &[])?,
    }
    let ending = drain(&mut reader, out, err);
    if ending == Ending::Unread {
        speaker.hang_up();
    }
    Ok((ending, speaker))
}

pub fn run(argv: Vec<OsString>) -> ExitCode {
    let parent = std::os::unix::process::parent_id();
    let plan = argv
        .iter()
        .map(|a| a.to_str().map(str::to_owned))
        .collect::<Option<Vec<String>>>()
        .and_then(|args| Plan::of(&args));
    let Some(plan) = plan else {
        return ssh_instead(&argv);
    };
    match connect(&plan, parent) {
        // Past the greeting there is no fallback to ssh: the command may already be running.
        Route::Link(stream) => carry(stream, &plan, parent),
        Route::Ssh => ssh_instead(&argv),
        Route::LoggedOut | Route::Gone => ExitCode::from(255),
    }
}

fn ssh_instead(argv: &[OsString]) -> ExitCode {
    let err = Command::new("ssh").args(argv).exec();
    ui::render_error(
        &fail!("cannot start ssh: {err}")
            .now("check that OpenSSH's ssh is on PATH")
            .into_err(),
    );
    ExitCode::from(255)
}

fn carry(stream: UnixStream, plan: &Plan, parent: u32) -> ExitCode {
    let terminal = std::io::stdin().is_terminal();
    let pty = match plan.tty {
        Tty::Force => true,
        Tty::Ask => terminal,
        Tty::No => false,
    };
    let pty_request = pty.then(|| {
        let (cols, rows) = window().unwrap_or((80, 24));
        let term = std::env::var("TERM").unwrap_or_else(|_| "xterm".into());
        (rows, cols, term)
    });
    let (Ok(mut out), Ok(mut err)) = (
        dup(std::io::stdout().as_fd()),
        dup(std::io::stderr().as_fd()),
    ) else {
        return ExitCode::from(255);
    };
    let input: Option<Box<dyn Read + Send>> = if plan.stdin_null {
        None
    } else {
        dup(std::io::stdin().as_fd())
            .ok()
            .map(|file| Box::new(file) as Box<dyn Read + Send>)
    };
    let raw = (pty && terminal).then(Raw::enter).flatten();
    let Ok(watch) = Watch::start(&stream, raw.is_some(), parent) else {
        return ExitCode::from(255);
    };
    let ending = exchange(stream, &plan.line, pty_request, input, &mut out, &mut err)
        .map_or(Ending::Lost, |(ending, _)| ending);
    let hung_by = watch.stop();
    drop(raw);
    match &ending {
        Ending::Lost if hung_by > 0 => {
            return ExitCode::from(crate::docker::signal_code(hung_by));
        }
        Ending::Lost if hung_by != 0 => return ExitCode::from(255),
        Ending::Lost => ui::warn(&format!(
            "the connection to {} closed before the command finished",
            plan.dest
        )),
        Ending::Failed(why) => {
            ui::warn(&format!("{} could not start the command: {why}", plan.dest))
        }
        _ => {}
    }
    ExitCode::from(ending.code())
}

fn dup(fd: BorrowedFd<'_>) -> io::Result<File> {
    Ok(File::from(fd.try_clone_to_owned()?))
}

fn window() -> Option<(u16, u16)> {
    ratatui::crossterm::terminal::size().ok()
}

struct Raw;

impl Raw {
    fn enter() -> Option<Raw> {
        ratatui::crossterm::terminal::enable_raw_mode()
            .ok()
            .map(|()| Raw)
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let _ = ratatui::crossterm::terminal::disable_raw_mode();
    }
}

struct Watch {
    stop: Arc<AtomicBool>,
    hung_by: Arc<AtomicI32>,
    signals: signal_hook::iterator::Handle,
}

impl Watch {
    fn start(stream: &UnixStream, window_too: bool, parent: u32) -> io::Result<Watch> {
        use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM, SIGWINCH};
        let speaker = Speaker::new(stream)?;
        let stop = Arc::new(AtomicBool::new(false));
        let hung_by = Arc::new(AtomicI32::new(0));
        let passed: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let watched = Duration::from_millis(200);

        if parent != 1 {
            let (stop, hung_by, speaker, passed) = (
                stop.clone(),
                hung_by.clone(),
                speaker.clone(),
                passed.clone(),
            );
            std::thread::spawn(move || {
                // A SIGKILLed caller tells nobody: end the channel so the command ends too.
                while !caller_gone(parent) {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(watched);
                }
                std::thread::sleep(Duration::from_millis(50));
                let passed_at = *passed.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(at) = passed_at {
                    while !stop.load(Ordering::Relaxed) && at.elapsed() < ENDING {
                        std::thread::sleep(watched);
                    }
                }
                if !stop.load(Ordering::Relaxed) {
                    hung_by.store(-1, Ordering::Relaxed);
                    speaker.hang_up();
                }
            });
        }

        let mut wanted = vec![SIGTERM, SIGINT, SIGHUP];
        if window_too {
            wanted.push(SIGWINCH);
        }
        let mut signals = signal_hook::iterator::Signals::new(&wanted)?;
        let handle = signals.handle();
        let hung = hung_by.clone();
        std::thread::spawn(move || {
            let mut first: Option<Instant> = None;
            for number in signals.forever() {
                let name = match number {
                    SIGWINCH => {
                        if let Some((cols, rows)) = window() {
                            let size = serde_json::json!({ "rows": rows, "cols": cols });
                            let _ = speaker.say(WINDOW, size.to_string().as_bytes());
                        }
                        continue;
                    }
                    SIGTERM => "TERM",
                    SIGINT => "INT",
                    _ => "HUP",
                };
                // A group-wide signal reaches us and the caller, who may pass it on: copies
                // within ECHO are one. The first goes to the command; a second ends the channel.
                if first.is_some_and(|at| at.elapsed() < ECHO) {
                    continue;
                }
                if first.is_some() || speaker.say(SIGNAL, name.as_bytes()).is_err() {
                    hung.store(number, Ordering::Relaxed);
                    speaker.hang_up();
                    return;
                }
                let now = Instant::now();
                first = Some(now);
                *passed.lock().unwrap_or_else(PoisonError::into_inner) = Some(now);
            }
        });
        Ok(Watch {
            stop,
            hung_by,
            signals: handle,
        })
    }

    fn stop(self) -> i32 {
        self.stop.store(true, Ordering::Relaxed);
        self.signals.close();
        self.hung_by.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn the_shared_masters_arguments_are_carried_over_the_link() {
        let mut args = words(
            "-o ControlMaster=auto -o ControlPath=/run/ulak/0123456789abcdef -o ControlPersist=600 \
             -o ConnectTimeout=10 -i /keys/id -oBatchMode=yes -t -- my-server",
        );
        args.push("docker 'ps' '-a'".into());
        let plan = Plan::of(&args).expect("carried");
        assert_eq!(plan.control, "/run/ulak/0123456789abcdef");
        assert_eq!(plan.dest, "my-server");
        assert_eq!(plan.line, "docker 'ps' '-a'");
        assert_eq!(plan.tty, Tty::Ask);
        assert!(!plan.stdin_null);
        assert_eq!(
            plan.connection,
            words(
                "-o ControlMaster=auto -o ControlPath=/run/ulak/0123456789abcdef \
                 -o ControlPersist=600 -o ConnectTimeout=10 -i /keys/id -o BatchMode=yes"
            )
        );
    }

    #[test]
    fn the_remote_words_are_joined_the_way_ssh_joins_them() {
        let plan = Plan::of(&words("-S /c/x -l me my-server docker ps -a")).expect("carried");
        assert_eq!(plan.dest, "my-server");
        assert_eq!(plan.line, "docker ps -a");
        assert_eq!(plan.connection, words("-S /c/x -l me"));
    }

    #[test]
    fn options_glued_to_their_letter_are_read_like_ssh_reads_them() {
        let plan = Plan::of(&words("-oControlPath=/c/x -Cp2222 -ttn -- h true")).expect("carried");
        assert_eq!(plan.control, "/c/x");
        assert_eq!(plan.tty, Tty::Force);
        assert!(plan.stdin_null);
        assert_eq!(plan.connection, words("-o ControlPath=/c/x -C -p 2222"));
        let spaced = Plan::of(&["-o", "ControlPath /c/y", "h", "true"].map(String::from));
        assert_eq!(spaced.map(|p| p.control).as_deref(), Some("/c/y"));
        assert_eq!(
            Plan::of(&words("-S /c/x -t -T h true")).unwrap().tty,
            Tty::No
        );
        assert_eq!(
            Plan::of(&words("-S /c/x -T -t h true")).unwrap().tty,
            Tty::Ask
        );
    }

    #[test]
    fn what_needs_a_session_or_ssh_itself_goes_to_ssh() {
        let cases = [
            "-o ControlMaster=no -S none -- h true",
            "-o ControlPath=none -- h true",
            "-- h true",
            "-S /c/x -- h",
            "-S /c/x -N -L 1:h:1 -- h",
            "-S /c/x -O exit -- h",
            "-S /c/x -W h:22 -- h",
            "-S /c/x -A -- h true",
            "-S /c/x -v -- h true",
            "-S /c/x -e none -- h true",
            "-S /c/x -o SendEnv=ULAK_TUNNEL -- h true",
            "-S /c/x -o RequestTTY=force -- h true",
            "-S /c/x -o",
        ];
        for case in cases {
            assert_eq!(Plan::of(&words(case)), None, "{case}");
        }
        assert!(Plan::of(&words("-o ControlMaster=auto -S /c/x -- h true")).is_some());
    }

    #[test]
    fn link_py_parses_on_every_python_the_server_may_have() {
        assert!(HELPER.is_ascii(), "link.py must stay ASCII");
        let out = crate::baseline::tests::newer_syntax_in(HELPER);
        assert!(
            out.status.success(),
            "link.py uses syntax older pythons cannot parse:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn a_frame_survives_the_wire_and_a_broken_one_is_an_error() {
        let mut wire = Vec::new();
        write_frame(&mut wire, STDOUT, b"hello").unwrap();
        write_frame(&mut wire, STDIN, b"").unwrap();
        let mut input = wire.as_slice();
        assert_eq!(
            read_frame(&mut input).unwrap(),
            Some((STDOUT, b"hello".to_vec()))
        );
        assert_eq!(read_frame(&mut input).unwrap(), Some((STDIN, Vec::new())));
        assert_eq!(read_frame(&mut input).unwrap(), None);
        assert!(read_frame(&mut &wire[..7]).is_err());
        let mut huge = vec![STDOUT];
        huge.extend_from_slice(&(MAX_FRAME + 1).to_be_bytes());
        assert!(read_frame(&mut huge.as_slice()).is_err());
    }

    #[test]
    fn the_helpers_answer_decides_whether_to_ask_again() {
        assert_eq!(
            helper_answer(
                b"ulak-link ready /run/user/0/ulak/link-x.sock\n",
                Some(0),
                false,
                true
            ),
            Started::Ready("/run/user/0/ulak/link-x.sock".into())
        );
        assert!(matches!(
            helper_answer(b"ulak-link ready /a:b/x.sock\n", Some(0), false, true),
            Started::Never(_)
        ));
        assert!(matches!(
            helper_answer(
                b"ulak-link refused: no private directory\n",
                Some(1),
                false,
                true
            ),
            Started::Never(_)
        ));
        assert!(matches!(
            helper_answer(b"", Some(127), false, true),
            Started::Never(_)
        ));
        assert!(matches!(
            helper_answer(b"", Some(1), false, true),
            Started::Never(_)
        ));
        assert_eq!(
            helper_answer(b"ulak-link stale\n", Some(0), false, true),
            Started::Stale
        );
        assert_eq!(helper_answer(b"", Some(255), false, true), Started::NotNow);
        assert_eq!(helper_answer(b"", None, true, true), Started::NotNow);
        assert!(matches!(
            helper_answer(b"ulak-link ready /tmp/\xff.sock\n", Some(0), false, true),
            Started::Never(_)
        ));
    }

    #[test]
    fn a_failed_login_is_the_answer_and_a_master_without_a_helper_is_ssh() {
        assert_eq!(
            helper_answer(b"", Some(255), false, false),
            Started::LoggedOut
        );
        assert_eq!(helper_answer(b"", None, false, false), Started::LoggedOut);
        assert_eq!(helper_answer(b"", None, true, false), Started::NotNow);
        assert!(matches!(
            helper_answer(b"", Some(127), false, false),
            Started::Never(_)
        ));
        assert_eq!(
            helper_answer(b"ulak-link ready /tmp/x.sock\n", Some(0), false, true),
            Started::Ready("/tmp/x.sock".into())
        );
    }

    #[test]
    fn a_signal_death_reads_as_this_machines_number_for_its_name() {
        assert_eq!(Ending::Signal("TERM".into(), 15).code(), 143);
        assert_eq!(Ending::Signal("KILL".into(), 9).code(), 137);
        assert_eq!(
            Ending::Signal("USR1".into(), 10).code(),
            128 + libc::SIGUSR1 as u8
        );
        assert_eq!(Ending::Signal("STKFLT".into(), 16).code(), 144);
        assert_eq!(Ending::Code(7).code(), 7);
        assert_eq!(Ending::Lost.code(), 255);
        assert_eq!(Ending::Unread.code(), 141);
        assert_eq!(Ending::Failed("no fork".into()).code(), 126);
        assert_eq!(Ending::Signal("RTMAX+9".into(), 300).code(), 130);
    }

    struct Served {
        child: std::process::Child,
        socket: PathBuf,
        dir: tempfile::TempDir,
    }

    impl Served {
        fn new() -> Served {
            Served::living(crate::ssh::CONTROL_PERSIST)
        }

        fn living(life: &str) -> Served {
            Served::spawn(life, None)
        }

        fn limited(descriptors: u32) -> Served {
            Served::spawn(crate::ssh::CONTROL_PERSIST, Some(descriptors))
        }

        fn spawn(life: &str, descriptors: Option<u32>) -> Served {
            // Short, for the unix socket path limit under macOS's TMPDIR.
            let dir = tempfile::Builder::new()
                .prefix("ulk")
                .tempdir_in("/tmp")
                .expect("temp dir");
            let script = dir.path().join("link.py");
            std::fs::write(&script, HELPER).unwrap();
            let socket = dir.path().join("s.sock");
            let limit = descriptors.map_or(String::new(), |n| format!("ulimit -n {n} && "));
            let child = Command::new("sh")
                .arg("-c")
                .arg(format!("{limit}exec python3 \"$@\""))
                .arg("sh")
                .arg(&script)
                .arg("serve")
                .arg(&socket)
                .arg(life)
                .spawn()
                .expect("python3 is required by the unit tests (CONTRIBUTING.md)");
            let until = Instant::now() + Duration::from_secs(10);
            while UnixStream::connect(&socket).is_err() {
                assert!(Instant::now() < until, "the helper never listened");
                std::thread::sleep(Duration::from_millis(20));
            }
            Served { child, socket, dir }
        }

        fn run(&self, line: &str, stdin: &[u8]) -> (Ending, Vec<u8>, Vec<u8>) {
            let stream = greet(&self.socket, GREETING).expect("greeted");
            let input: Box<dyn Read + Send> = Box::new(io::Cursor::new(stdin.to_vec()));
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let (ending, _) =
                exchange(stream, line, None, Some(input), &mut out, &mut err).unwrap();
            (ending, out, err)
        }

        fn open(&self, line: &str) -> (Speaker, UnixStream) {
            let stream = greet(&self.socket, GREETING).expect("greeted");
            let speaker = Speaker::new(&stream).unwrap();
            speaker.say(OPEN, &request(line, None)).unwrap();
            speaker.say(STDIN, &[]).unwrap();
            (speaker, stream)
        }
    }

    impl Drop for Served {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn alive(pid: i32) -> bool {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn wait_for_pid(path: &Path) -> i32 {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(pid) = std::fs::read_to_string(path)
                .ok()
                .and_then(|s| s.trim().parse().ok())
            {
                return pid;
            }
            assert!(Instant::now() < until, "the command never started");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_command_over_the_link_keeps_its_streams_and_its_exit_code_apart() {
        let served = Served::new();
        let (ending, out, err) = served.run("printf 'a\\0b'; printf oops >&2; exit 3", b"");
        assert_eq!(ending, Ending::Code(3));
        assert_eq!(out, b"a\0b");
        assert_eq!(err, b"oops");
    }

    #[test]
    fn stdin_reaches_the_command_byte_for_byte_and_then_ends() {
        let served = Served::new();
        let blob: Vec<u8> = (0..3_000_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let (ending, out, _) = served.run("cat", &blob);
        assert_eq!(ending, Ending::Code(0));
        assert!(
            out == blob,
            "{} bytes came back for {}",
            out.len(),
            blob.len()
        );
        let (ending, out, _) = served.run("sh -s", b"echo one\nexit 4\n");
        assert_eq!((ending, out), (Ending::Code(4), b"one\n".to_vec()));
    }

    #[test]
    fn a_command_that_ends_before_its_stdin_does_still_answers() {
        let served = Served::new();
        let blob = vec![b'x'; 8 << 20];
        let (ending, out, _) = served.run("head -c 5; exit 6", &blob);
        assert_eq!((ending, out), (Ending::Code(6), b"xxxxx".to_vec()));
    }

    #[test]
    fn a_command_killed_on_the_server_says_by_which_signal() {
        let served = Served::new();
        let (ending, _, _) = served.run("kill -TERM $$", b"");
        assert!(
            matches!(&ending, Ending::Signal(name, _) if name == "TERM"),
            "{ending:?}"
        );
        assert_eq!(ending.code(), 143);
    }

    #[test]
    fn a_line_the_shell_cannot_run_answers_like_a_shell() {
        let served = Served::new();
        let (ending, _, err) = served.run("no-such-command-ulak-test", b"");
        assert_eq!(ending, Ending::Code(127));
        assert!(!err.is_empty());
    }

    #[test]
    fn a_channel_that_closes_first_takes_its_command_group_with_it() {
        let served = Served::new();
        let pidfile = served.dir.path().join("pid");
        let (speaker, stream) = served.open(&format!(
            "sleep 300 & echo $! > {}; wait",
            sh_quote(pidfile.to_str().unwrap())
        ));
        let pid = wait_for_pid(&pidfile);
        drop((speaker, stream));
        let until = Instant::now() + Duration::from_secs(10);
        while alive(pid) {
            assert!(
                Instant::now() < until,
                "a background child outlived its channel by 10 s"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn a_command_that_answered_keeps_what_it_started() {
        let served = Served::new();
        let pidfile = served.dir.path().join("pid");
        let (ending, _, _) = served.run(
            &format!(
                "sleep 30 </dev/null >/dev/null 2>&1 & echo $! > {}",
                sh_quote(pidfile.to_str().unwrap())
            ),
            b"",
        );
        assert_eq!(ending, Ending::Code(0));
        let pid = wait_for_pid(&pidfile);
        std::thread::sleep(Duration::from_millis(500));
        assert!(alive(pid), "a detached child was hung up after its answer");
        let _ = Command::new("kill").arg(pid.to_string()).status();
    }

    #[test]
    fn a_signal_passed_along_the_channel_reaches_the_command() {
        let served = Served::new();
        let (speaker, mut reader) = served
            .open("trap 'echo got-term; exit 9' TERM; echo ready; while :; do sleep 0.1; done");
        let mut seen = Vec::new();
        let exit = loop {
            match read_frame(&mut reader).unwrap() {
                Some((STDOUT, bytes)) => {
                    let first = seen.is_empty();
                    seen.extend_from_slice(&bytes);
                    if first {
                        speaker.say(SIGNAL, b"TERM").unwrap();
                    }
                }
                Some((EXIT, payload)) => {
                    break serde_json::from_slice::<serde_json::Value>(&payload).unwrap();
                }
                Some(_) => {}
                None => panic!("the channel closed without an answer"),
            }
        };
        assert_eq!(String::from_utf8_lossy(&seen), "ready\ngot-term\n");
        assert_eq!(exit["code"], 9);
    }

    #[test]
    fn a_signal_that_races_its_request_still_reaches_the_command() {
        let served = Served::new();
        let stream = greet(&served.socket, GREETING).unwrap();
        let speaker = Speaker::new(&stream).unwrap();
        let mut reader = stream;
        speaker.say(SIGNAL, b"TERM").unwrap();
        speaker.say(OPEN, &request("sleep 30", None)).unwrap();
        speaker.say(STDIN, &[]).unwrap();
        let started = Instant::now();
        let ending = drain(&mut reader, &mut Vec::new(), &mut Vec::new());
        assert!(
            matches!(&ending, Ending::Signal(name, _) if name == "TERM"),
            "{ending:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_helper_out_of_room_says_so_before_the_request() {
        // 72 descriptors: room for two channels (link.py, `channels`).
        let served = Served::limited(72);
        let held = [served.open("sleep 30"), served.open("sleep 30")];
        assert_eq!(greet(&served.socket, GREETING).err(), Some(Fault::Full));
        drop(held);
        let until = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            match greet(&served.socket, GREETING) {
                Ok(stream) => break stream,
                Err(Fault::Full) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(fault) => panic!("no room came back: {fault:?}"),
            }
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let (ending, _) = exchange(stream, "echo room", None, None, &mut out, &mut err).unwrap();
        assert_eq!((ending, out), (Ending::Code(0), b"room\n".to_vec()));
    }

    #[test]
    fn a_helper_told_to_stop_hangs_up_what_it_runs() {
        let served = Served::new();
        let pidfile = served.dir.path().join("pid");
        let _held = served.open(&format!(
            "sleep 300 & echo $! > {}; wait",
            sh_quote(pidfile.to_str().unwrap())
        ));
        let pid = wait_for_pid(&pidfile);
        let helper = served.child.id().to_string();
        assert!(
            Command::new("kill")
                .args(["-TERM", &helper])
                .status()
                .unwrap()
                .success()
        );
        let until = Instant::now() + Duration::from_secs(10);
        while alive(pid) {
            assert!(
                Instant::now() < until,
                "a command outlived its helper by 10 s"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn a_pty_commands_last_output_reaches_a_client_that_reads_slowly() {
        struct Slow<R>(R, usize);
        impl<R: Read> Read for Slow<R> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.1 >= 4096 {
                    std::thread::sleep(Duration::from_millis(20));
                    self.1 = 0;
                }
                let n = buf.len().min(4096);
                let got = self.0.read(&mut buf[..n])?;
                self.1 += got;
                Ok(got)
            }
        }
        // The command ends with the terminal still holding its last output
        // and the helper still waiting to send what came before: nothing is
        // read here while it writes, and it writes until the terminal has
        // taken nothing for half a second, then says how much went in. A
        // stall called early only makes it write less; every byte counted
        // is still owed. The reader must not be what decides when the
        // command ends: reading 200 KB/s while `head | tr; echo END; touch
        // done` ran, macOS (Darwin 25.6.0) had 4 to 9 KB unread once `done`
        // existed, 26 to 47 ms of reading, and under load the answer came
        // before `done` was seen, in 3 runs of 20.
        //
        // Measured on Linux, a helper that stopped reading the terminal at
        // DRAIN lost the last 10 KB in one run of two. macOS cannot lose
        // them that way: its kernel holds the command's exit until the
        // terminal is read (`ps` shows it `E`, exiting, for all of the
        // pause below), so DRAIN starts only once nothing is left.
        const FILL: &str = r#"
import os, select, sys, time
os.set_blocking(1, False)
block, wrote, moved = b"x" * 4096, 0, time.monotonic()
while time.monotonic() - moved < 0.5:
    try:
        wrote += os.write(1, block)
        moved = time.monotonic()
    except BlockingIOError:
        select.select([], [1], [], 0.05)
# A terminal closed while it does not block drops what it holds (macOS).
os.set_blocking(1, True)
with open(sys.argv[1] + ".tmp", "w") as said:
    said.write(str(wrote))
os.rename(sys.argv[1] + ".tmp", sys.argv[1])
"#;
        let served = Served::new();
        let count = served.dir.path().join("wrote");
        let stream = greet(&served.socket, GREETING).unwrap();
        let speaker = Speaker::new(&stream).unwrap();
        let line = format!(
            "python3 -c {} {}",
            sh_quote(FILL),
            sh_quote(count.to_str().unwrap())
        );
        speaker
            .say(OPEN, &request(&line, Some((24, 80, "dumb".into()))))
            .unwrap();
        speaker.say(STDIN, &[]).unwrap();
        let until = Instant::now() + Duration::from_secs(30);
        while !count.exists() {
            assert!(
                Instant::now() < until,
                "the command never said how much it wrote"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let wrote: usize = std::fs::read_to_string(&count).unwrap().parse().unwrap();
        // Well past link.py's DRAIN of one second.
        std::thread::sleep(Duration::from_millis(2500));
        let mut reader = Slow(stream, 0);
        let mut out = Vec::new();
        let exit = loop {
            match read_frame(&mut reader).unwrap() {
                Some((STDOUT, bytes)) => out.extend_from_slice(&bytes),
                Some((EXIT, payload)) => {
                    break serde_json::from_slice::<serde_json::Value>(&payload).unwrap();
                }
                Some(_) => {}
                None => panic!("the channel closed without an answer"),
            }
        };
        assert_eq!(exit["code"], 0, "{:?}", String::from_utf8_lossy(&out));
        assert!(wrote > 0, "the command wrote nothing");
        assert!(out.iter().all(|&b| b == b'x'), "not the command's output");
        assert_eq!(out.len(), wrote, "the end of the output was cut");
    }

    #[test]
    fn a_pty_command_has_a_terminal_of_the_size_asked_for_and_follows_a_resize() {
        let served = Served::new();
        let stream = greet(&served.socket, GREETING).unwrap();
        let speaker = Speaker::new(&stream).unwrap();
        let mut reader = stream;
        speaker
            .say(
                OPEN,
                &request(
                    "test -t 0 && test -t 1 && stty size && read go && stty size",
                    Some((33, 101, "xterm".into())),
                ),
            )
            .unwrap();
        let mut seen = String::new();
        let mut resized = false;
        let exit = loop {
            match read_frame(&mut reader).unwrap() {
                Some((STDOUT, bytes)) => {
                    seen.push_str(&String::from_utf8_lossy(&bytes));
                    if seen.contains("33 101") && !resized {
                        resized = true;
                        speaker
                            .say(WINDOW, br#"{"rows": 40, "cols": 120}"#)
                            .unwrap();
                        speaker.say(STDIN, b"go\n").unwrap();
                    }
                }
                Some((EXIT, payload)) => {
                    break serde_json::from_slice::<serde_json::Value>(&payload).unwrap();
                }
                Some(_) => {}
                None => panic!("the channel closed without an answer"),
            }
        };
        assert_eq!(exit["code"], 0, "{seen:?}");
        assert!(seen.contains("40 120"), "{seen:?}");
    }

    #[test]
    fn a_pty_command_answers_when_it_ends_whatever_it_left_behind() {
        let served = Served::new();
        let stream = greet(&served.socket, GREETING).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let started = Instant::now();
        let (ending, _) = exchange(
            stream,
            "trap '' HUP; sleep 30 & echo pid=$!; echo bye",
            Some((24, 80, "xterm".into())),
            None,
            &mut out,
            &mut err,
        )
        .unwrap();
        let elapsed = started.elapsed();
        let seen = String::from_utf8_lossy(&out);
        let pid: i32 = seen
            .split("pid=")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|pid| pid.parse().ok())
            .unwrap_or_else(|| panic!("no pid in {seen:?}"));
        let left_behind = alive(pid);
        let _ = Command::new("kill").arg(pid.to_string()).status();
        assert_eq!(ending, Ending::Code(0));
        assert!(seen.contains("bye"), "{seen:?}");
        assert!(
            elapsed < Duration::from_secs(10),
            "the answer waited {elapsed:?} for a background child"
        );
        assert!(left_behind, "a child that ignores SIGHUP was killed");
    }

    #[test]
    fn forty_commands_at_once_all_run_side_by_side() {
        let served = Arc::new(Served::new());
        let started = Instant::now();
        let handles: Vec<_> = (0..40)
            .map(|i| {
                let served = Arc::clone(&served);
                std::thread::spawn(move || served.run(&format!("sleep 1; echo {i}"), b""))
            })
            .collect();
        for (i, handle) in handles.into_iter().enumerate() {
            let (ending, out, _) = handle.join().unwrap();
            assert_eq!(ending, Ending::Code(0));
            assert_eq!(out, format!("{i}\n").into_bytes());
        }
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "40 one-second commands took {:?}: they waited for each other",
            started.elapsed()
        );
    }

    #[test]
    fn a_reader_that_stops_reading_holds_back_only_its_own_channel() {
        let served = Served::new();
        let stalled = served.open("yes");
        std::thread::sleep(Duration::from_millis(300));
        let started = Instant::now();
        for _ in 0..5 {
            let (ending, out, _) = served.run("echo fine", b"");
            assert_eq!((ending, out), (Ending::Code(0), b"fine\n".to_vec()));
        }
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(stalled);
    }

    #[test]
    fn a_greeting_from_something_else_is_not_the_helper() {
        let dir = tempfile::Builder::new()
            .prefix("ulk")
            .tempdir_in("/tmp")
            .unwrap();
        let path = dir.path().join("s.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let talker = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            write_frame(&mut conn, HELLO, br#"{"v": 99}"#).unwrap();
            let (conn, _) = listener.accept().unwrap();
            drop(conn);
            let (_silent, _) = listener.accept().unwrap();
            std::thread::sleep(Duration::from_millis(600));
        });
        assert_eq!(greet(&path, GREETING).err(), Some(Fault::Garbled));
        assert_eq!(greet(&path, GREETING).err(), Some(Fault::Refused));
        assert_eq!(
            greet(&path, Duration::from_millis(200)).err(),
            Some(Fault::Silent)
        );
        talker.join().unwrap();
        drop(dir);
        assert_eq!(greet(&path, GREETING).err(), Some(Fault::Absent));
    }

    #[test]
    fn a_helper_past_its_life_finishes_its_commands_and_then_leaves() {
        let mut served = Served::living("1");
        let started = served.open("sleep 2; echo finished");
        let (_speaker, mut reader) = started;
        std::thread::sleep(Duration::from_millis(1500));
        assert!(
            !served.socket.exists(),
            "a helper past its life kept its name"
        );
        assert_eq!(greet(&served.socket, GREETING).err(), Some(Fault::Absent));
        assert!(
            served.child.try_wait().unwrap().is_none(),
            "the helper left with a command still running"
        );
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(drain(&mut reader, &mut out, &mut err), Ending::Code(0));
        assert_eq!(out, b"finished\n");
        drop(reader);
        let until = Instant::now() + Duration::from_secs(5);
        while served.child.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < until,
                "a retired helper with nothing to do stayed"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn a_start_finds_its_connections_helper_and_another_connection_gets_its_own() {
        let home = tempfile::Builder::new()
            .prefix("ulk")
            .tempdir_in("/tmp")
            .unwrap();
        let start_from = |connection: &str| {
            let mut child = Command::new("sh")
                .arg("-c")
                .arg(start_line())
                .env("XDG_RUNTIME_DIR", home.path())
                .env("HOME", home.path())
                .env("SSH_CONNECTION", connection)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(HELPER.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            out.stdout
        };
        let start = || start_from("192.0.2.1 50000 192.0.2.2 22");
        let first = start();
        let Started::Ready(path) = helper_answer(&first, Some(0), false, true) else {
            panic!("{}", String::from_utf8_lossy(&first));
        };
        assert!(
            path.starts_with(home.path().to_str().unwrap()),
            "{path} is not under XDG_RUNTIME_DIR"
        );
        assert_eq!(start(), first);
        let Started::Ready(other) = helper_answer(
            &start_from("192.0.2.1 50001 192.0.2.2 22"),
            Some(0),
            false,
            true,
        ) else {
            panic!("another connection's helper did not start");
        };
        assert_ne!(other, path);
        let stream = greet(Path::new(&path), GREETING).expect("the started helper answers");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let (ending, _) = exchange(stream, "pwd", None, None, &mut out, &mut err).unwrap();
        assert_eq!(ending, Ending::Code(0));
        let pwd = String::from_utf8(out).unwrap();
        assert_eq!(
            Path::new(pwd.trim()).canonicalize().unwrap(),
            home.path().canonicalize().unwrap()
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_file(&other).unwrap();
    }
}
