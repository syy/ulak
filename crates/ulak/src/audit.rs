//! The audit trail: every ssh/rsync argv, values redacted, appended to a private JSONL file.

use std::io::Write;
use std::sync::{Mutex, OnceLock};

static CONTEXT: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
static WRITER: Mutex<()> = Mutex::new(());

pub fn set_context(path_hash: &str) {
    let _ = CONTEXT.set(trail(path_hash));
}

fn trail(path_hash: &str) -> Option<std::path::PathBuf> {
    crate::invocation::state_dir().map(|state| state.join(path_hash).join("commands.jsonl"))
}

/// Failures are swallowed: the audit trail must never break the operation it audits.
pub fn record(kind: &str, argv: &[String], exit: Option<i32>) {
    let Some(Some(path)) = CONTEXT.get() else {
        return;
    };
    append(path, kind, argv, exit);
}

/// Never sets `CONTEXT`: the agent installs before the command binds it to its workspace.
pub fn record_command_in(
    trail_name: &str,
    kind: &str,
    cmd: &std::process::Command,
    exit: Option<i32>,
) {
    let Some(path) = trail(trail_name) else {
        return;
    };
    append(&path, kind, &argv_of(cmd), exit);
}

fn append(path: &std::path::Path, kind: &str, argv: &[String], exit: Option<i32>) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let entry = serde_json::json!({
        "ts_unix": now.as_secs(),
        "ts_ms": now.as_millis() as u64,
        "kind": kind,
        "argv": argv.iter().map(|a| redact(a)).collect::<Vec<_>>(),
        "exit": exit,
    });
    let dir = path.parent().unwrap();
    let _ = crate::invocation::private_dir(dir);
    // One `write` under a process-wide lock: O_APPEND orders only whole writes.
    let line = format!("{entry}\n");
    let _guard = WRITER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

pub fn record_command(kind: &str, cmd: &std::process::Command, exit: Option<i32>) {
    record(kind, &argv_of(cmd), exit);
}

fn argv_of(cmd: &std::process::Command) -> Vec<String> {
    let mut argv = vec![cmd.get_program().to_string_lossy().into_owned()];
    argv.extend(cmd.get_args().map(|a| a.to_string_lossy().into_owned()));
    argv
}

const KV_FLAGS: &[&str] = &[
    "-e",
    "--env",
    "-l",
    "--label",
    "--build-arg",
    "--annotation",
];

/// Leading shell quotes are skipped for the key check: sh_quote's `'` must not defeat it.
fn redact(arg: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut pair_follows = false;
    for word in arg.split(' ') {
        let vouched = std::mem::take(&mut pair_follows);
        let stripped = word.trim_start_matches(['\'', '"']);
        let prefix = &word[..word.len() - stripped.len()];
        if KV_FLAGS.contains(&stripped) {
            pair_follows = true;
            out.push(word.to_string());
            continue;
        }
        let body = match stripped.split_once('=') {
            Some((flag, pair)) if KV_FLAGS.contains(&flag) => {
                format!("{flag}={}", hide_value(pair, true))
            }
            // A short flag swallows the rest of its word, even in a cluster (`-iteK=V` sets K), so
            // everything up to the first `=` is kept.
            _ if stripped.starts_with('-') && !stripped.starts_with("--") => {
                hide_value(stripped, true)
            }
            _ => hide_value(stripped, vouched && !stripped.starts_with('-')),
        };
        out.push(format!("{prefix}{body}"));
    }
    out.join(" ")
}

pub(crate) fn hide_value(word: &str, vouched: bool) -> String {
    match word.split_once('=') {
        Some((key, _))
            if !key.is_empty()
                && (vouched || key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')) =>
        {
            format!("{key}=***")
        }
        _ => word.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_records_never_interleave_on_one_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("commands.jsonl");
        let argv: Vec<String> = (0..40)
            .map(|i| format!("--filter=+ /site/dir{i}/***"))
            .collect();
        std::thread::scope(|scope| {
            for kind in ["ssh-common", "ssh"] {
                let (path, argv) = (&path, &argv);
                scope.spawn(move || {
                    for _ in 0..200 {
                        append(path, kind, argv, Some(0));
                    }
                });
            }
        });
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 400);
        for line in lines {
            let row: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("a trail line is not one record: {e}: {line}"));
            assert_eq!(row["argv"].as_array().map(Vec::len), Some(40));
        }
    }

    fn trail_line(args: &[&str], secret_flags: &[&str]) -> String {
        let args: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
        let spelled = crate::passthrough::redact_argv(&args, secret_flags)
            .iter()
            .map(|a| crate::ssh::sh_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        redact(&spelled)
    }

    fn leaks(cases: &[&[&str]], secret_flags: &[&str]) -> Vec<String> {
        cases
            .iter()
            .map(|args| (args, trail_line(args, secret_flags)))
            .filter(|(_, line)| line.contains("s3cret"))
            .map(|(args, line)| format!("{args:?} → {line}"))
            .collect()
    }

    #[test]
    fn an_env_value_never_reaches_the_trail_in_any_spelling() {
        let cases: &[&[&str]] = &[
            &["run", "-e", "DB_PASSWORD=s3cret", "web"],
            &["run", "--env", "DB_PASSWORD=s3cret", "web"],
            &["run", "--env=DB_PASSWORD=s3cret", "web"],
            &["run", "-eDB_PASSWORD=s3cret", "web"],
            &["run", "-ieDB_PASSWORD=s3cret", "web"],
            &["run", "-ite", "DB_PASSWORD=s3cret", "web"],
        ];
        assert_eq!(leaks(cases, &[]), Vec::<String>::new());
        for args in cases {
            let line = trail_line(args, &[]);
            assert!(
                line.contains("DB_PASSWORD"),
                "{args:?} lost the key: {line}"
            );
        }
    }

    #[test]
    fn the_other_key_value_flags_lose_their_value_too() {
        let cases: &[&[&str]] = &[
            &["build", "--build-arg=NPM_TOKEN=s3cret", "."],
            &["build", "--build-arg", "NPM_TOKEN=s3cret", "."],
            &["build", "--label=com.acme.tier=s3cret", "."],
            &["build", "--label", "com.acme.tier=s3cret", "."],
            &[
                "build",
                "--annotation=org.opencontainers.image.url=s3cret",
                ".",
            ],
            &["run", "-lcom.acme.tier=s3cret", "web"],
        ];
        assert_eq!(leaks(cases, &[]), Vec::<String>::new());
    }

    #[test]
    fn a_catalog_secret_flag_is_covered_in_every_spelling() {
        let joined: &[&[&str]] = &[
            &["swarm", "join", "--token=SWMTKN-s3cret", "h:2377"],
            &["swarm", "join", "--token", "SWMTKN-s3cret", "h:2377"],
        ];
        assert_eq!(leaks(joined, &["--token"]), Vec::<String>::new());
        let password: &[&[&str]] = &[
            &["login", "-p", "s3cret", "reg.io"],
            &["login", "-ps3cret", "reg.io"],
            &["login", "--password=s3cret", "reg.io"],
        ];
        assert_eq!(leaks(password, &["-p", "--password"]), Vec::<String>::new());
    }

    #[test]
    fn the_shape_of_a_command_survives_redaction() {
        let line = trail_line(
            &["run", "--filter=dangling", "-p8080:80", "-v/data:/data"],
            &[],
        );
        assert!(
            line.contains("--filter=dangling"),
            "the filter is the question being asked, not a payload: {line}"
        );
        assert!(
            line.contains("-p8080:80"),
            "a published port is not a secret: {line}"
        );
        assert!(
            line.contains("-v/data:/data"),
            "a bind mount is not a secret: {line}"
        );
    }

    #[test]
    fn env_values_are_redacted() {
        assert_eq!(
            redact("cd dir && COMPOSE_PROFILES='dev' docker compose up"),
            "cd dir && COMPOSE_PROFILES=*** docker compose up"
        );
        assert_eq!(redact("plain words only"), "plain words only");
        assert_eq!(redact("--filter=P /data"), "--filter=P /data");
        assert_eq!(
            redact("run -e 'DB_PASSWORD=s3cret' web"),
            "run -e 'DB_PASSWORD=*** web"
        );
    }
}
