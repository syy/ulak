//! `buildx history trace`: serve the viewer on the server and forward the same port home.

use std::io::IsTerminal;
use std::net::TcpListener;
use std::process::ExitCode;

use anyhow::{Context, Result};

use crate::buildflags::{self, Grammar, Words};
use crate::catalog::Resolved;
use crate::docker::{Remote, Tty, remote_line, status_code, stdin_when};
use crate::ui::{self, fail};

const TRACE: Grammar = Grammar {
    values: &[("--addr", None), ("--builder", None), ("--compare", None)],
    switches: &[("--debug", Some('D')), ("--help", Some('h'))],
};

const LOOPBACK: &str = "127.0.0.1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Print,
    Serve,
}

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
    // Not the master, whose forwards outlive us. `-tt`: Buildx serves only to a console,
    // and sshd's hangup of the pty ends the viewer with this connection.
    let mut cmd = remote.ssh.direct_command();
    cmd.args(["-tt", "-o", "ExitOnForwardFailure=yes", "-L"])
        .arg(format!("{LOOPBACK}:{port}:{LOOPBACK}:{port}"))
        .arg("--")
        .arg(&remote.ssh.dest)
        .arg(&line);
    cmd.stdin(stdin_when(false));
    let status = cmd
        .status()
        .context("cannot spawn ssh for the trace viewer")?;
    crate::passthrough::record_ssh_audit(&cmd, &redacted, status.code());
    status_code(status)
}

// Inserted before every other argument, so a `--` or a REF cannot swallow it.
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

// The window until ssh binds it is a race ssh loses out loud (`ExitOnForwardFailure`).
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
