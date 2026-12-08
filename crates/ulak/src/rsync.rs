//! The local rsync binary, its version floor, and reading what it says.
//!
//! ulak prefers Homebrew's rsync explicitly and refuses anything older
//! than 3.2 (`local_rsync`): on macOS, bare `rsync` can resolve to Apple's
//! openrsync (protocol 29), which is deliberately refused. The floor also
//! guarantees the fixed-width `%i` itemize field `parse_itemized` relies
//! on. A failed pass is mapped to an error with a concrete next step
//! (`map_rsync_failure`). sync.rs owns every rsync invocation and its
//! filter chain; this module owns no transfer and no policy.

use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

use anyhow::Result;

use crate::ssh::Ssh;
use crate::ui::fail;

#[derive(Debug, PartialEq)]
pub(crate) enum Event {
    Push(String),
    Delete(String),
}

/// The %i itemize field is exactly 11 chars (protocol >= 30, guaranteed
/// by the rsync >= 3.2 floor) plus one separator space — fixed-width
/// splitting keeps names with leading spaces intact.
pub(crate) fn parse_itemized(stdout: &str) -> Vec<Event> {
    let mut events = Vec::new();
    for line in stdout.lines() {
        let (Some(flags), Some(path)) = (line.get(..12), line.get(12..)) else {
            continue;
        };
        if path.is_empty() || !flags.ends_with(' ') {
            continue;
        }
        if flags.starts_with("*deleting") {
            events.push(Event::Delete(path.trim_end_matches('/').to_string()));
            continue;
        }
        let f = flags.as_bytes();
        // '<' SENT to the remote — ulak always pushes, so this is the
        // common case and missing it made every sync report "0 changes"
        // (and watch look asleep). '>' received, 'c' created locally on
        // the receiver (dirs, symlinks), 'h' hard-linked.
        if matches!(f[0], b'<' | b'>' | b'c' | b'h') {
            // Symlink lines read "name -> target"; keep just the name.
            let path = if f[1] == b'L' {
                path.split(" -> ").next().unwrap_or(path)
            } else {
                path
            };
            events.push(Event::Push(path.to_string()));
        }
    }
    events
}

pub(crate) fn map_rsync_failure(
    code: Option<i32>,
    stderr: &str,
    ssh: &Ssh,
    sync: &str,
    doctor: &str,
) -> anyhow::Error {
    let stderr = stderr.trim();
    let brief: String = stderr.lines().take(4).collect::<Vec<_>>().join("\n  ");
    if stderr.contains("command not found") || stderr.contains("No such file") && code == Some(127)
    {
        return fail!("the server has no usable rsync")
            .now(format!(
                "install it: ssh {} 'apt-get install -y rsync'  (or your distro's equivalent)",
                ssh.dest
            ))
            .now(format!("then verify with: {doctor}"))
            .into_err();
    }
    // 30: rsync's own --timeout=60 fired. The transfer was alive when it
    // started, so this is a link that went away mid-flight, not a setup
    // problem — say that instead of sending the user to doctor.
    if code == Some(30) {
        return fail!(
            "the transfer to {} stalled for 60 seconds and rsync gave up",
            ssh.dest
        )
        .now(format!(
            "check the link: ssh -o ConnectTimeout=10 {} true",
            ssh.dest
        ))
        .now(format!(
            "nothing was deleted; rerun when the connection is back: {sync}"
        ))
        .into_err();
    }
    if code == Some(12) || stderr.contains("protocol") {
        return fail!("rsync protocol error talking to {}:\n  {brief}", ssh.dest)
            .now(format!(
                "check the remote rsync version (need >= 3.2): {doctor}"
            ))
            .into_err();
    }
    if stderr.contains("No space left") {
        return fail!("the server disk filled up mid-sync:\n  {brief}")
            .now(format!(
                "free space, e.g.: ssh {} 'docker system df && docker system prune'",
                ssh.dest
            ))
            .into_err();
    }
    fail!(
        "rsync failed (exit {}):\n  {brief}",
        code.map(|c| c.to_string()).unwrap_or_else(|| "?".into())
    )
    .now(format!("test the connection: ssh {} true", ssh.dest))
    .now(format!("run the preflight checks: {doctor}"))
    .into_err()
}

/// ulak prefers Homebrew's rsync EXPLICITLY: on macOS, bare `rsync`
/// can resolve to Apple's openrsync (protocol 29 — unusable), and PATH
/// order differs per shell. Design decision, not an accident.
const RSYNC_CANDIDATES: &[&str] = &["/opt/homebrew/bin/rsync", "/usr/local/bin/rsync", "rsync"];

pub fn local_rsync() -> Result<PathBuf> {
    static FOUND: OnceLock<Option<PathBuf>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            RSYNC_CANDIDATES.iter().find_map(|c| {
                rsync_version(c)
                    .filter(|v| *v >= (3, 2))
                    .map(|_| PathBuf::from(c))
            })
        })
        .clone()
        .ok_or_else(|| {
            fail!("no rsync >= 3.2 found on this machine (Apple's openrsync is not enough)")
                .now("macOS: brew install rsync")
                .now("linux: apt-get install rsync  (or your distro's equivalent)")
                .into_err()
        })
}

pub fn rsync_version(bin: &str) -> Option<(u32, u32)> {
    let mut cmd = Command::new(bin);
    cmd.arg("--version");
    let out = crate::proc::run_bounded(&mut cmd, None, crate::proc::PROBE).ok()?;
    if !out.status.success() || out.timed_out {
        return None;
    }
    parse_rsync_version(&String::from_utf8_lossy(&out.stdout))
}

pub fn parse_rsync_version(text: &str) -> Option<(u32, u32)> {
    // "rsync  version 3.4.4  protocol version 32"
    // openrsync: "openrsync: protocol version 29\nrsync version 2.6.9 ..."
    let line = text.lines().find(|l| l.contains("version"))?;
    if line.contains("openrsync") {
        return Some((0, 0));
    }
    let ver = line
        .split_whitespace()
        .skip_while(|w| *w != "version")
        .nth(1)?;
    let mut it = ver.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    Some((it.next()?, it.next().unwrap_or(0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn itemize_parsing() {
        // Real push output: rsync marks files it SENDS with '<'. (The
        // '>' shape here is the pull direction, kept so both are
        // covered — reading it as the only transfer marker was a
        // measured bug: every sync reported zero changes.)
        let out = "<f+++++++++ new.txt\n\
                   <f.st......  leading-space.txt\n\
                   >f+++++++++ pulled.txt\n\
                   cd+++++++++ sub/\n\
                   cL+++++++++ link -> ../target\n\
                   .d..t...... touched-dir/\n\
                   *deleting   gone.txt\n\
                   *deleting   olddir/\n";
        let events = parse_itemized(out);
        let pushes: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::Push(p) => Some(p.as_str()),
                _ => None,
            })
            .collect();
        let deletes: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::Delete(p) => Some(p.as_str()),
                _ => None,
            })
            .collect();
        // .d attr-only line skipped; symlink keeps its name, not target;
        // fixed-width split preserves the leading space in the name.
        assert_eq!(
            pushes,
            vec![
                "new.txt",
                " leading-space.txt",
                "pulled.txt",
                "sub/",
                "link"
            ]
        );
        assert_eq!(deletes, vec!["gone.txt", "olddir"]);
    }

    /// An error that only says no is a dead end, and rsync's exit codes
    /// are where a user is least able to work out the next step alone.
    /// Every branch here names one, and it has to be the RIGHT one:
    /// "run doctor" is wrong guidance for a link that died mid-transfer,
    /// and "install rsync" is wrong for a disk that filled up.
    #[test]
    fn every_rsync_failure_says_what_to_do_next() {
        let ssh = Ssh::new("my-server").expect("an ssh handle");
        let said = |code: Option<i32>, stderr: &str| {
            crate::ui::flatten(&map_rsync_failure(
                code,
                stderr,
                &ssh,
                "ulak sync",
                "ulak doctor",
            ))
        };

        let missing = said(Some(127), "bash: line 1: rsync: command not found\n");
        assert!(
            missing.contains("no usable rsync") && missing.contains("apt-get install -y rsync"),
            "{missing}"
        );
        assert!(missing.contains("ulak doctor"), "{missing}");

        // 30 is rsync's own --timeout=60. The transfer was alive when it
        // started, so this is a link that went away mid-flight — sending
        // the user to doctor would send them looking for a setup problem
        // that is not there.
        let stalled = said(Some(30), "io timeout after 60 seconds\n");
        assert!(
            stalled.contains("stalled for 60 seconds") && stalled.contains("ConnectTimeout=10"),
            "{stalled}"
        );
        assert!(
            stalled.contains("nothing was deleted"),
            "the one thing a user needs to know before rerunning: {stalled}"
        );
        assert!(
            !stalled.contains("no usable rsync"),
            "a dead link is not a missing binary: {stalled}"
        );

        let protocol = said(Some(12), "rsync: protocol incompatibility\n");
        assert!(
            protocol.contains("protocol error") && protocol.contains(">= 3.2"),
            "{protocol}"
        );
        // Version-skew is announced by the message, not the code, on a
        // server that answers with something else entirely.
        let by_text = said(Some(1), "unknown protocol version\n");
        assert!(by_text.contains("protocol error"), "{by_text}");

        let full = said(
            Some(11),
            "rsync: write failed: No space left on device (28)\n",
        );
        assert!(
            full.contains("disk filled up") && full.contains("docker system df"),
            "{full}"
        );

        // Anything else still has to hand over a next step and the
        // stderr that caused it — this is the branch a user reaches with
        // an exit code nobody has seen before.
        let other = said(Some(23), "rsync: some files could not be transferred\n");
        assert!(
            other.contains("exit 23")
                && other.contains("some files could not be transferred")
                && other.contains("ssh my-server true")
                && other.contains("ulak doctor"),
            "{other}"
        );
        // A signal death has no code at all, and "exit ?" is still an
        // answer; an unwrap here would abort the sync with a panic.
        let signalled = said(None, "");
        assert!(signalled.contains("exit ?"), "{signalled}");
    }

    #[test]
    fn version_parsing() {
        assert_eq!(
            parse_rsync_version("rsync  version 3.4.4  protocol version 32"),
            Some((3, 4))
        );
        assert_eq!(
            parse_rsync_version("rsync  version v3.2.7  protocol version 31"),
            Some((0, 2)) // "v3" fails to parse major — rejected as too old
        );
        assert_eq!(
            parse_rsync_version("openrsync: protocol version 29"),
            Some((0, 0))
        );
        assert_eq!(parse_rsync_version("no such thing"), None);
    }
}
