//! Bounded subprocesses. Pipes drain on their own threads from spawn: an unread child blocks
//! once its pipe buffer fills.

use std::io::Read;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

pub const SCRIPT: Duration = Duration::from_secs(60);

pub const PROBE: Duration = Duration::from_secs(15);

pub const STREAM: Duration = Duration::from_secs(5);

pub const BOOTSTRAP: Duration = Duration::from_secs(120);

pub const RECONCILE: Duration = Duration::from_secs(900);

pub struct Budget {
    until: Instant,
}

impl Budget {
    pub fn new(limit: Duration) -> Budget {
        Budget {
            until: Instant::now() + limit,
        }
    }

    pub fn remaining(&self) -> Duration {
        self.until
            .saturating_duration_since(Instant::now())
            .max(Duration::from_secs(1))
    }
}

// A grandchild (rsync's own ssh) can hold our pipes open past the reap, so the drains get
// one grace, shared by both pipes, and then we take what arrived.
const DRAIN_GRACE: Duration = Duration::from_secs(5);

pub struct Bounded {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
}

impl Bounded {
    pub fn into_output(self) -> Output {
        Output {
            status: self.status,
            stdout: self.stdout,
            stderr: self.stderr,
        }
    }
}

pub fn run_bounded(cmd: &mut Command, stdin: Option<Vec<u8>>, limit: Duration) -> Result<Bounded> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("cannot spawn {program}"))?;

    if let Some(payload) = stdin {
        let mut sink = child.stdin.take().expect("piped stdin");
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = sink.write_all(&payload);
            // `sink` drops here: that drop IS the child's EOF.
        });
    }
    let out = drain(child.stdout.take().expect("piped stdout"));
    let err = drain(child.stderr.take().expect("piped stderr"));

    let (status, timed_out) = match wait_for(&mut child, limit)? {
        Some(status) => (status, false),
        None => {
            let _ = child.kill();
            let status = child.wait().context("cannot reap the timed-out child")?;
            (status, true)
        }
    };

    let give_up = Instant::now() + DRAIN_GRACE;
    Ok(Bounded {
        status,
        stdout: out.take_by(give_up),
        stderr: err.take_by(give_up),
        timed_out,
    })
}

pub fn wait_for(child: &mut Child, limit: Duration) -> Result<Option<ExitStatus>> {
    let deadline = Instant::now() + limit;
    let mut nap = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait().context("cannot poll a child process")? {
            return Ok(Some(status));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        std::thread::sleep(nap.min(left));
        nap = (nap * 2).min(Duration::from_millis(50));
    }
}

struct Drain {
    so_far: Arc<Mutex<Vec<u8>>>,
    eof: mpsc::Receiver<()>,
}

fn drain<R: Read + Send + 'static>(mut pipe: R) -> Drain {
    let so_far = Arc::new(Mutex::new(Vec::new()));
    let (tx, eof) = mpsc::channel();
    let into = Arc::clone(&so_far);
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => grab(&into).extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = tx.send(());
    });
    Drain { so_far, eof }
}

impl Drain {
    fn take_by(self, deadline: Instant) -> Vec<u8> {
        let _ = self
            .eof
            .recv_timeout(deadline.saturating_duration_since(Instant::now()));
        std::mem::take(&mut *grab(&self.so_far))
    }
}

fn grab(bytes: &Mutex<Vec<u8>>) -> std::sync::MutexGuard<'_, Vec<u8>> {
    bytes.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_that_never_ends_is_killed_at_the_deadline() {
        let started = Instant::now();
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        let out = run_bounded(&mut cmd, None, Duration::from_millis(300)).unwrap();
        assert!(out.timed_out, "the deadline must fire");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "killing a child that holds its own pipes owes no grace, but took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_grandchild_holding_the_pipes_costs_one_grace_and_not_one_each() {
        // `sleep 30 & wait`: no shell can exec a background job away, so a grandchild holds pipes.
        let started = Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & wait"]);
        let out = run_bounded(&mut cmd, None, Duration::from_millis(300)).unwrap();
        assert!(out.timed_out, "the deadline must fire");
        assert!(
            started.elapsed() < Duration::from_millis(300) + DRAIN_GRACE + Duration::from_secs(2),
            "one deadline plus one grace is the whole bill, but it took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_timed_out_command_still_reports_what_it_managed_to_say() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo talking; echo dying >&2; sleep 30 & wait"]);
        let out = run_bounded(&mut cmd, None, Duration::from_millis(300)).unwrap();
        assert!(out.timed_out, "the deadline must fire");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "talking\n");
        assert_eq!(String::from_utf8_lossy(&out.stderr), "dying\n");
    }

    #[test]
    fn output_bigger_than_a_pipe_buffer_does_not_deadlock() {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "yes 0123456789abcdefghijklmnopqrstuvwxyz | head -c 524288",
        ]);
        let out = run_bounded(&mut cmd, None, Duration::from_secs(20)).unwrap();
        assert!(!out.timed_out, "large output must not hit the deadline");
        assert_eq!(out.stdout.len(), 524_288);
        assert_eq!(out.status.code(), Some(0));
    }

    #[test]
    fn stdin_is_fed_and_closed_so_the_child_sees_eof() {
        let mut cmd = Command::new("sh");
        cmd.arg("-s");
        let payload = b"printf 'hello %s\\n' world\n".to_vec();
        let out = run_bounded(&mut cmd, Some(payload), Duration::from_secs(20)).unwrap();
        assert!(!out.timed_out);
        assert_eq!(String::from_utf8_lossy(&out.stdout), "hello world\n");
    }

    #[test]
    fn a_large_stdin_payload_does_not_deadlock_either() {
        let mut script = String::from("n=0\nwhile IFS= read -r p; do n=$((n+1)); done <<'END'\n");
        for i in 0..40_000 {
            script.push_str(&format!("path/number/{i}\n"));
        }
        script.push_str("END\nprintf 'lines %s\\n' \"$n\"\n");
        assert!(
            script.len() > 512_000,
            "payload must exceed any pipe buffer"
        );

        let mut cmd = Command::new("sh");
        cmd.arg("-s");
        let out =
            run_bounded(&mut cmd, Some(script.into_bytes()), Duration::from_secs(30)).unwrap();
        assert!(!out.timed_out);
        assert_eq!(String::from_utf8_lossy(&out.stdout), "lines 40000\n");
    }

    #[test]
    fn one_budget_covers_every_leg_of_a_reconcile() {
        let budget = Budget::new(Duration::from_secs(10));
        let first = budget.remaining();
        assert!(first <= Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(120));
        assert!(
            budget.remaining() < first,
            "a later leg must get LESS time, not a fresh window"
        );

        let spent = Budget::new(Duration::from_millis(1));
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(spent.remaining(), Duration::from_secs(1));
    }

    #[test]
    fn stderr_and_exit_codes_survive() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo out; echo err >&2; exit 7"]);
        let out = run_bounded(&mut cmd, None, Duration::from_secs(20)).unwrap();
        assert_eq!(out.status.code(), Some(7));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "out\n");
        assert_eq!(String::from_utf8_lossy(&out.stderr), "err\n");
    }
}
