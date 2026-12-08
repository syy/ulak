//! `buildx history trace`: a build's trace viewer, served on the server
//! and brought home on the same port.
//!
//! What the command does was read from Buildx 0.37.2's source
//! (`commands/history/trace.go`); `--help` on that client agrees on every
//! flag. It loads the record's trace from the builder, then picks one of
//! two behaviours:
//!
//! * **Print.** With no `--compare` and a stdout that is not a console it
//!   writes the trace as Jaeger JSON and exits. That is an ordinary
//!   daemon call, so it is forwarded with no pty — which is also what
//!   keeps the far side's stdout from being a console.
//! * **Serve.** Otherwise it listens on `--addr` (default
//!   `127.0.0.1:0`), prints `Trace available at http://ADDR/trace/ID`,
//!   tries to open a browser on THAT machine, and serves until
//!   interrupted. Forwarded bare, the port is on the server's loopback
//!   and the URL opens nothing here.
//!
//! Serve mode therefore runs on its own ssh connection carrying one
//! forward, `127.0.0.1:P → 127.0.0.1:P`, with `--addr 127.0.0.1:P` given
//! to Buildx. One number on both ends is what makes the URL Buildx prints
//! true on this machine without rewriting its output, and a port already
//! taken on either end fails out loud: `ExitOnForwardFailure` here, a
//! bind error from Buildx there.
//!
//! The connection is `direct_command`, never the shared master: a
//! forward handed to the master outlives this process (`forward.rs`
//! says how long). It always gets a pty (`-tt`), for two reasons. Without
//! `--compare` the far side must see a console or it prints instead of
//! serving. And a pty is what ties the viewer to this connection: when
//! ssh goes, sshd hangs the pty up and Buildx dies of SIGHUP, where a
//! viewer started on a plain channel would keep its port until someone
//! found it. That lifetime is read from sshd and Go's signal defaults,
//! not measured end to end on a server.
//!
//! `--addr` naming any other host is refused: the only address Ulak can
//! bring home is the server's loopback, and a public bind is not
//! something to do on someone's behalf. `--compare` names a second build
//! RECORD, not a file, and travels untouched.

use std::io::IsTerminal;
use std::net::TcpListener;
use std::process::ExitCode;

use anyhow::{Context, Result};

use crate::buildflags::{self, Grammar, Words};
use crate::catalog::Resolved;
use crate::docker::{Remote, Tty, remote_line, status_code, stdin_when};
use crate::ui::{self, fail};

/// `docker buildx history trace --help`, Buildx 0.37.2.
const TRACE: Grammar = Grammar {
    values: &[("--addr", None), ("--builder", None), ("--compare", None)],
    switches: &[("--debug", Some('D')), ("--help", Some('h'))],
};

const LOOPBACK: &str = "127.0.0.1";

/// What Buildx will do with this invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Write the trace as JSON on stdout and exit.
    Print,
    /// Serve the viewer until interrupted.
    Serve,
}

/// Buildx's own choice, made on this machine's behalf: it serves when
/// it has something to compare or a console to show a URL on.
pub fn mode(compare: bool, stdout_is_a_terminal: bool) -> Mode {
    if compare || stdout_is_a_terminal {
        Mode::Serve
    } else {
        Mode::Print
    }
}

pub fn run(resolved: &Resolved) -> Result<ExitCode> {
    let argv = &resolved.argv;
    let words = buildflags::read(argv, resolved.tail_start, &TRACE);
    let remote = Remote::open()?;
    // `--compare=` is the empty string, which Buildx reads as none.
    let compare = words
        .last(&["--compare"])
        .and_then(|f| f.value.clone())
        .is_some_and(|(_, span)| !span.is_empty());
    if words.on(argv, "--help") || mode(compare, std::io::stdout().is_terminal()) == Mode::Print {
        return status_code(remote.docker_with_stdin(
            argv,
            None,
            Tty::Never,
            &[],
            stdin_when(false),
        )?);
    }

    let (args, port) = serve_args(argv, resolved.tail_start, &words, free_port)?;
    ui::info(&format!(
        "the trace viewer runs on {}; {LOOPBACK}:{port} here is tunnelled to it, so the URL below opens on this machine — Ctrl-C stops both",
        remote.ssh.dest
    ));
    let (line, redacted) = remote_line(&args, None, &[]);
    let mut cmd = remote.ssh.direct_command();
    cmd.args(["-tt", "-o", "ExitOnForwardFailure=yes", "-L"])
        .arg(format!("{LOOPBACK}:{port}:{LOOPBACK}:{port}"))
        .arg("--")
        .arg(&remote.ssh.dest)
        .arg(&line);
    // A terminal's stdin carries the Ctrl-C that stops the viewer; a
    // piped one belongs to whatever reads it next.
    cmd.stdin(stdin_when(false));
    let status = cmd
        .status()
        .context("cannot spawn ssh for the trace viewer")?;
    crate::passthrough::record_ssh_audit(&cmd, &redacted, status.code());
    status_code(status)
}

/// The argv for serve mode and the port it serves on: the user's own
/// `--addr 127.0.0.1:N` kept, a `:0` given a real number, and none at all
/// given one — inserted before every other argument, so a `--` or a REF
/// cannot swallow it.
fn serve_args(
    argv: &[String],
    tail_start: usize,
    words: &Words,
    pick: impl FnOnce() -> Result<u16>,
) -> Result<(Vec<String>, u16)> {
    let mut args = argv.to_vec();
    let Some(flag) = words.last(&["--addr"]) else {
        let port = pick()?;
        args.insert(tail_start, format!("--addr={LOOPBACK}:{port}"));
        return Ok((args, port));
    };
    let Some((index, span)) = flag.value.clone() else {
        return Err(fail!("{} needs an address", flag.typed)
            .now(format!(
                "for example: --addr {LOOPBACK}:16686, or leave it out"
            ))
            .into_err());
    };
    let raw = &argv[index][span.clone()];
    let port = raw
        .strip_prefix(LOOPBACK)
        .and_then(|rest| rest.strip_prefix(':'))
        .and_then(|n| n.parse::<u16>().ok());
    let Some(port) = port else {
        return Err(fail!(
            "{} {raw} binds the trace viewer somewhere Ulak cannot bring home",
            flag.typed
        )
        .now(format!(
            "the viewer runs on the server and only its {LOOPBACK} comes back through the tunnel — use --addr {LOOPBACK}:PORT, or leave it out"
        ))
        .into_err());
    };
    if port != 0 {
        return Ok((args, port));
    }
    let port = pick()?;
    args[index].replace_range(span, &format!("{LOOPBACK}:{port}"));
    Ok((args, port))
}

/// A port free on this machine's loopback right now. The window between
/// here and ssh binding it is a race ssh loses out loud.
fn free_port() -> Result<u16> {
    let listener = TcpListener::bind((LOOPBACK, 0)).context("cannot find a free local port")?;
    Ok(listener.local_addr()?.port())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    fn serve(args: &[&str]) -> Result<(Vec<String>, u16)> {
        let argv = v(args);
        let words = buildflags::read(&argv, 3, &TRACE);
        serve_args(&argv, 3, &words, || Ok(40123))
    }

    #[test]
    fn buildx_serves_only_with_a_comparison_or_a_console() {
        assert_eq!(mode(false, false), Mode::Print);
        assert_eq!(mode(false, true), Mode::Serve);
        assert_eq!(mode(true, false), Mode::Serve);
        assert_eq!(mode(true, true), Mode::Serve);
    }

    #[test]
    fn the_server_is_told_the_port_that_comes_home() {
        let (args, port) = serve(&["buildx", "history", "trace", "--", "rec1"]).unwrap();
        assert_eq!(port, 40123);
        assert_eq!(
            args,
            v(&[
                "buildx",
                "history",
                "trace",
                "--addr=127.0.0.1:40123",
                "--",
                "rec1"
            ])
        );
        let (args, port) = serve(&[
            "builder",
            "history",
            "trace",
            "--addr",
            "127.0.0.1:0",
            "rec1",
        ])
        .unwrap();
        assert_eq!(port, 40123);
        assert_eq!(args[4], "127.0.0.1:40123");
    }

    #[test]
    fn a_loopback_port_the_user_chose_is_kept_on_both_ends() {
        let (args, port) = serve(&[
            "buildx",
            "history",
            "trace",
            "--addr=127.0.0.1:0",
            "--addr=127.0.0.1:16686",
        ])
        .unwrap();
        assert_eq!(port, 16686);
        assert_eq!(args[4], "--addr=127.0.0.1:16686");
    }

    #[test]
    fn an_address_that_cannot_come_home_is_refused_by_the_flag_typed() {
        for addr in [
            "0.0.0.0:8080",
            ":8080",
            "localhost:8080",
            "10.0.0.5:0",
            "127.0.0.1",
        ] {
            let attached = format!("--addr={addr}");
            for args in [
                vec!["buildx", "history", "trace", "--addr", addr],
                vec!["builder", "history", "trace", &attached],
            ] {
                let text = ui::flatten(&serve(&args).unwrap_err());
                assert!(text.contains(&format!("--addr {addr} binds")), "{text}");
            }
        }
        let err = serve(&["buildx", "history", "trace", "--addr"]).unwrap_err();
        assert!(ui::flatten(&err).contains("needs an address"));
    }

    #[test]
    fn a_comparison_is_a_record_and_travels_untouched() {
        let argv = v(&[
            "buildx",
            "history",
            "trace",
            "--compare",
            "./not-a-path",
            "rec1",
        ]);
        let words = buildflags::read(&argv, 3, &TRACE);
        assert_eq!(words.positionals, vec![5]);
        let (args, _) = serve_args(&argv, 3, &words, || Ok(1)).unwrap();
        assert_eq!(args[5..], v(&["./not-a-path", "rec1"]));
    }
}
