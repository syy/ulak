//! commands.jsonl — the audit trail. "What did ulak actually run?"
//! must never be unanswerable: every ssh/rsync argv is appended, with
//! its exit code, to a per-workspace JSONL file under the user's state
//! dir (NOT the project — audit lines must never sync to the server).
//!
//! Secrets hygiene: values of KEY=VALUE assignments inside recorded
//! command strings are redacted — argv shape is auditable, env values
//! are not part of the record. This is the LAST gate, and deliberately
//! the widest: `passthrough::redact_argv` knows which flags a given
//! command treats as secret, but only commands that route through the
//! catalog reach it, and everything ever written reaches this.
//!
//! One line per record, written in ONE `write` under a process-wide lock.
//! A full survey records the server's hashing and its file inventory from
//! two threads at once; `writeln!` of a JSON value is many small writes,
//! and O_APPEND only orders whole writes, so two records once arrived
//! interleaved and the trail stopped being JSONL. The lock covers this
//! process; the single write is what covers a second one.
//!
//! A trail is bounded: past `CAP` it is renamed aside to
//! `commands.jsonl.1`, replacing the previous one, and the next record
//! starts a fresh file, so a trail keeps its newest `CAP` to 2×`CAP`
//! bytes. Nothing else ever trimmed it — `clean` and `clean --prune`
//! leave the trail alone, and `service install` rotates the service LOG,
//! a different file. Measured on a macOS client, with no fault involved:
//! a service watching one live stack records its 15-second probe
//! (1 149 bytes) and nothing else while idle, which is 4 records and
//! 4.6 kB a minute, 6.6 MB a day; the trail of an installed 0.3.1 service
//! held 300 995 records after 66 days, 95 % of them `ssh` records of that
//! size, in 410 MB.
//!
//! Renamed aside, never rewritten in place. The service, an interactive
//! command and the agent's installer append to the same trails from
//! different processes, and one of them can be between its `open` and
//! its `write` when another rotates. Its record then lands in the file
//! that was just renamed, which is kept; "copy the tail to a temporary
//! file and rename it over" would hand that write to an unlinked inode.
//! Two processes must not both rotate, or the second replaces the `.1`
//! the first just made with a nearly empty file: `commands.jsonl.lock`
//! serialises them and the size is read again under it. `land` covers
//! the one case renaming alone does not.

use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

static CONTEXT: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
static WRITER: Mutex<()> = Mutex::new(());

/// Where a trail is rotated, so one that is being written to settles at
/// no more than twice this, plus a record. Chosen from the measured
/// rates: at the header's 6.6 MB a day it is two and a half days of a
/// service watching one live stack, so that trail always reaches back
/// between two and a half and five days; and it is some three hundred
/// `compose up`s of a workspace trail (32 to 52 kB each, measured on a
/// 33-file project).
///
/// A trail that was already larger when this arrived is renamed whole
/// by its next record and only goes at the rotation after that, a cap
/// of records later. One that nothing appends to again is never
/// touched: only a writer rotates.
const CAP: u64 = 16 * 1024 * 1024;

/// Bind the audit log to a workspace (by path-hash). Called once after
/// project discovery; recording is a no-op before that.
pub fn set_context(path_hash: &str) {
    let _ = CONTEXT.set(trail(path_hash));
}

/// Same state root as the ledger, the lock and the footprint cache — it
/// used to hard-code ~/.local/state and ignore XDG_STATE_HOME.
fn trail(path_hash: &str) -> Option<std::path::PathBuf> {
    crate::invocation::state_dir().map(|state| state.join(path_hash).join("commands.jsonl"))
}

/// Append one entry. Failures are swallowed — the audit trail must
/// never break the operation it audits.
pub fn record(kind: &str, argv: &[String], exit: Option<i32>) {
    let Some(Some(path)) = CONTEXT.get() else {
        return;
    };
    append(path, kind, argv, exit);
}

/// Record into a NAMED trail without touching the process-wide context.
///
/// The agent installs itself during an ordinary command — the first one
/// typed in a terminal — and `CONTEXT` is a `OnceLock` bound to that
/// command's workspace moments later. Setting it early would silently
/// misfile the whole command's ssh and rsync argv under the service, and
/// not setting it at all would leave "ulak wrote a login item"
/// unrecorded. Neither is acceptable, so this writes straight to the
/// trail it names.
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

fn append(path: &Path, kind: &str, argv: &[String], exit: Option<i32>) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    // Whole seconds for readers that sort or filter; milliseconds beside
    // them because a reconcile is several commands inside one second, and
    // "which of them was slow" is a question the trail exists to answer.
    let entry = serde_json::json!({
        "ts_unix": now.as_secs(),
        "ts_ms": now.as_millis() as u64,
        "kind": kind,
        "argv": argv.iter().map(|a| redact(a)).collect::<Vec<_>>(),
        "exit": exit,
    });
    append_line(path, &format!("{entry}\n"), CAP);
}

/// One record, in one `write`, into a trail that is rotated past `cap`.
fn append_line(path: &Path, line: &str, cap: u64) {
    // The trail names hosts and paths — keep it private.
    let Some(dir) = path.parent() else {
        return;
    };
    let _ = crate::invocation::private_dir(dir);
    let _guard = WRITER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    write_record(path, line, cap);
}

/// What one process does to a trail, with nothing shared but the files:
/// everything below has to hold between two of these that know nothing
/// of each other.
fn write_record(path: &Path, line: &str, cap: u64) {
    let Ok(file) = open_trail(path) else {
        return;
    };
    if land(file, path, line) > cap {
        rotate(path, cap);
    }
}

/// Not `invocation::write_private`, which truncates: this file is only
/// ever appended to. The mode is the same one, and like there it only
/// applies when the file is created — `land` repairs a trail that an
/// older ulak left at 0644.
fn open_trail(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
}

/// Write `line` through `file` and answer how long that file now is.
///
/// `file` may have been opened before another process rotated. Once is
/// harmless: the record lands in `commands.jsonl.1`. Twice is not — the
/// file this handle names has then been REPLACED as `.1` and is linked
/// nowhere, so the write succeeds and the record is gone. The link count
/// says so, and the record is written again to whatever the path names
/// now. That takes a writer stalled between its `open` and its `write`
/// while others fill a whole further `cap`, which a suspended process is;
/// the answer costs no extra call, because the size is asked for anyway.
fn land(mut file: std::fs::File, path: &Path, line: &str) -> u64 {
    // Twice is enough: a handle opened HERE is written to at once.
    for _ in 0..2 {
        if file.write_all(line.as_bytes()).is_err() {
            return 0;
        }
        let Ok(meta) = file.metadata() else {
            return 0;
        };
        if meta.mode() & 0o077 != 0 {
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        if meta.nlink() > 0 {
            return meta.len();
        }
        match open_trail(path) {
            Ok(current) => file = current,
            Err(_) => return 0,
        }
    }
    0
}

/// `commands.jsonl` → `commands.jsonl.1`, `commands.jsonl.lock`.
fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Rename a trail that has outgrown `cap` aside, unless another process
/// is doing so or has just done it.
///
/// Never waits: a rotation that cannot have the lock is somebody else's
/// rotation, and the next record asks again. The size is read from the
/// PATH under the lock rather than taken from the caller, whose handle
/// may name the file that was already renamed.
fn rotate(path: &Path, cap: u64) {
    let Ok(lock) = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(beside(path, ".lock"))
    else {
        return;
    };
    if lock.try_lock().is_err() {
        return;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > cap) {
        let _ = std::fs::rename(path, beside(path, ".1"));
    }
    let _ = lock.unlock();
}

/// Record a std::process::Command (program + args) after it ran.
pub fn record_command(kind: &str, cmd: &std::process::Command, exit: Option<i32>) {
    record(kind, &argv_of(cmd), exit);
}

fn argv_of(cmd: &std::process::Command) -> Vec<String> {
    let mut argv = vec![cmd.get_program().to_string_lossy().into_owned()];
    argv.extend(cmd.get_args().map(|a| a.to_string_lossy().into_owned()));
    argv
}

/// Flags whose value is a user-supplied `KEY=VALUE` pair.
///
/// The judgement this list encodes: the key stays, the value goes.
/// `--env` is not inherently secret and blanking every env var would
/// gut the trail for the question it is read for — "what was that
/// container actually handed?" — while keeping the value is how
/// `--env=DB_PASSWORD=hunter2` ended up in a plaintext file that
/// outlives the container by years. `DB_PASSWORD=***` answers the first
/// question and not the second, so that is the line.
///
/// `--label` and `--annotation` are here for consistency rather than
/// suspicion. An env-shaped label already lost its value to the rule
/// below; a dotted one (`--label com.acme.tier=prod`) kept it purely
/// because of the key's charset, and a redactor whose reach depends on
/// whether the user's key happens to contain a dot is not a policy.
const KV_FLAGS: &[&str] = &[
    "-e",
    "--env",
    "-l",
    "--label",
    "--build-arg",
    "--annotation",
];

/// Redact VALUE in every `KEY=VALUE` word (env assignments may carry
/// profile lists today and someone's secret tomorrow). Leading shell
/// quotes are stripped for the key check — sh_quote glues a `'` onto
/// quoted assignments and must not defeat redaction.
///
/// pflag gives the same env var five spellings and docker honours every
/// one of them; only the ones with a space in them used to be redacted
/// here, so `--env=DB_PASSWORD=hunter2` was written out verbatim.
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
            // `--env=KEY=VALUE`: the flag vouches for the rest of its own
            // word, so the key is whatever docker accepts there.
            Some((flag, pair)) if KV_FLAGS.contains(&flag) => {
                format!("{flag}={}", hide_value(pair, true))
            }
            // A short flag swallows the rest of its own word, and a
            // CLUSTER of them does too: `-eK=V` and `-iteK=V` both reach
            // the daemon with K set (measured, docker 29.4).
            // `attached_short` recognises the first shape and cannot see
            // the second without a real pflag parser, so neither is
            // parsed here — everything up to the first `=` is kept, which
            // leaves the flag AND the key readable. Being broad costs
            // nothing legible: `buildx build -o type=local` already
            // reaches the trail as `type=***`, so all that changes is
            // that writing a flag attached no longer keeps the value
            // writing it spaced has always dropped.
            _ if stripped.starts_with('-') && !stripped.starts_with("--") => {
                hide_value(stripped, true)
            }
            // A pair the previous word introduced (`--label com.acme.k=v`).
            // Guarded on not looking like a flag, so a boolean short
            // option that happens to precede one cannot drag it in.
            _ => hide_value(stripped, vouched && !stripped.starts_with('-')),
        };
        out.push(format!("{prefix}{body}"));
    }
    out.join(" ")
}

/// Drop the VALUE of a `KEY=VALUE` word, keeping the key.
///
/// `vouched` means a flag has already said this word is a pair, so the
/// key may be dotted, hyphenated, anything. Without that word of honour
/// the key has to LOOK like an environment variable, and that is what
/// keeps the rest of the trail legible: `--filter=dangling` is the
/// question being asked, not a payload, and a reader needs to see it.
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

    /// Two threads recording at once — the survey's server hashing and
    /// its file inventory — must leave a trail where every line is one
    /// record. Measured before the lock: a JSONL reader of the trail hit
    /// `{"argv":["ssh","-o",{"argv":[...` on line 5.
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

    fn numbered(i: usize) -> String {
        format!("{{\"n\":{i},\"pad\":\"{}\"}}\n", "x".repeat(80))
    }

    /// Every `n` a trail file holds, in order. Panics on a line that is
    /// not one whole record.
    fn numbers_in(path: &Path) -> Vec<u64> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let row: serde_json::Value = serde_json::from_str(line)
                    .unwrap_or_else(|e| panic!("a trail line is not one record: {e}: {line}"));
                row["n"].as_u64().expect("a numbered record")
            })
            .collect()
    }

    fn mode_of(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().mode() & 0o777
    }

    /// The bound itself, and which end survives it: 2 000 records of
    /// ~100 bytes through a 10 kB cap leave the newest ones, unbroken,
    /// in at most two caps and one record of disk.
    #[test]
    fn a_trail_past_its_cap_keeps_only_its_newest_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("commands.jsonl");
        let cap = 10_000;
        for i in 0..2_000 {
            append_line(&path, &numbered(i), cap);
        }
        let old = beside(&path, ".1");
        let held = std::fs::metadata(&path).unwrap().len() + std::fs::metadata(&old).unwrap().len();
        assert!(
            held <= 2 * cap + numbered(0).len() as u64,
            "{held} bytes kept under a {cap}-byte cap"
        );
        assert!(held >= cap, "rotation threw away more than it had to");
        let mut kept = numbers_in(&old);
        kept.extend(numbers_in(&path));
        let first = kept[0];
        assert_eq!(
            kept,
            (first..2_000).collect::<Vec<_>>(),
            "what is kept must be the unbroken newest end of what was written"
        );
        // Private, all three: the trail names hosts and paths.
        for file in [path.clone(), old, beside(&path, ".lock")] {
            assert_eq!(mode_of(&file), 0o600, "{}", file.display());
        }
    }

    /// The service and an interactive command, as two processes are: no
    /// shared mutex (`write_record`, not `append_line`), each with its
    /// own handle on the lock. Together they write one and a half caps,
    /// so exactly one rotation is due and NOTHING may be discarded —
    /// every record has to be in one of the two files, once. Two
    /// rotations racing (the second renaming a nearly empty file over
    /// the first one's `.1`) is what loses records here.
    #[test]
    fn two_writers_rotating_at_once_lose_and_repeat_no_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("commands.jsonl");
        let (writers, each) = (4, 600);
        let total = writers * each;
        let cap = (total * numbered(0).len() * 2 / 3) as u64;
        std::thread::scope(|scope| {
            for w in 0..writers {
                let path = &path;
                scope.spawn(move || {
                    for i in 0..each {
                        write_record(path, &numbered(w * each + i), cap);
                    }
                });
            }
        });
        let old = beside(&path, ".1");
        assert!(old.exists(), "one and a half caps must have rotated once");
        let mut seen = numbers_in(&old);
        seen.extend(numbers_in(&path));
        seen.sort_unstable();
        assert_eq!(seen, (0..total as u64).collect::<Vec<_>>());
        assert_eq!(mode_of(&path), 0o600);
        assert_eq!(mode_of(&old), 0o600);
    }

    /// A writer that opened the trail and was then held up. One rotation
    /// later its record belongs in `.1`, where the file it opened now
    /// lives. Two rotations later that file is linked nowhere, and a
    /// write into it would succeed and vanish.
    #[test]
    fn a_record_written_through_a_handle_that_was_rotated_away_still_lands() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("commands.jsonl");
        let old = beside(&path, ".1");
        let rotate_by_hand = |n: usize| {
            std::fs::rename(&path, &old).unwrap();
            append_line(&path, &numbered(n), u64::MAX);
        };

        append_line(&path, &numbered(0), u64::MAX);
        let stalled = open_trail(&path).unwrap();
        rotate_by_hand(1);
        land(stalled, &path, &numbered(2));
        assert_eq!(numbers_in(&old), [0, 2]);
        assert_eq!(numbers_in(&path), [1]);

        let stalled = open_trail(&path).unwrap();
        rotate_by_hand(3);
        rotate_by_hand(4);
        land(stalled, &path, &numbered(5));
        assert_eq!(numbers_in(&old), [3]);
        assert_eq!(numbers_in(&path), [4, 5]);
    }

    /// Before rotation the trail was created with the process umask —
    /// 0644 inside a 0700 directory. The next record fixes the file an
    /// older ulak left behind rather than only new ones.
    #[test]
    fn a_trail_an_older_ulak_left_readable_becomes_private_on_the_next_record() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("commands.jsonl");
        std::fs::write(&path, numbered(0)).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        append_line(&path, &numbered(1), u64::MAX);
        assert_eq!(mode_of(&path), 0o600);
        assert_eq!(numbers_in(&path), [0, 1]);
    }

    /// The exact text one `docker …` argv leaves on disk. A value only
    /// counts as safe if it survives NEITHER gate: `Remote::spell`
    /// redacts and sh-quotes on the way into the remote command string,
    /// and `append` redacts that string again on the way to the file.
    fn trail_line(args: &[&str], secret_flags: &[&str]) -> String {
        let args: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
        let spelled = crate::passthrough::redact_argv(&args, secret_flags)
            .iter()
            .map(|a| crate::ssh::sh_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        redact(&spelled)
    }

    /// Every spelling that leaks `s3cret`, named. Collected rather than
    /// asserted one at a time: the interesting failure is WHICH of pflag's
    /// spellings the redactor forgot, and stopping at the first one hides
    /// the rest.
    fn leaks(cases: &[&[&str]], secret_flags: &[&str]) -> Vec<String> {
        cases
            .iter()
            .map(|args| (args, trail_line(args, secret_flags)))
            .filter(|(_, line)| line.contains("s3cret"))
            .map(|(args, line)| format!("{args:?} → {line}"))
            .collect()
    }

    /// pflag accepts four spellings of the same env var and docker 29.4
    /// honours all of them (measured — `-ieFOO=bar` sets FOO too, because
    /// a short flag swallows the rest of its word even inside a cluster).
    /// The trail used to redact only the ones with a space in them, so a
    /// user who typed `--env=` or `-e` attached got their secret written
    /// to a plaintext file for the life of the disk.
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
        // The key is the half worth keeping — a trail of `-e ***` answers
        // nothing about which variable the container was handed.
        for args in cases {
            let line = trail_line(args, &[]);
            assert!(
                line.contains("DB_PASSWORD"),
                "{args:?} lost the key: {line}"
            );
        }
    }

    /// The same payload shape under the other flags that carry one. An
    /// env-shaped key already lost its value here; a dotted one kept it,
    /// purely because of the key's charset.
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

    /// The catalog's own secret flags, for the same three spellings —
    /// `redact_argv` is supposed to cover all of them, and this is the
    /// test that says so out loud.
    #[test]
    fn a_catalog_secret_flag_is_covered_in_every_spelling() {
        let joined: &[&[&str]] = &[
            &["swarm", "join", "--token=SWMTKN-s3cret", "h:2377"],
            &["swarm", "join", "--token", "SWMTKN-s3cret", "h:2377"],
        ];
        assert_eq!(leaks(joined, &["--token"]), Vec::<String>::new());
        // `login -p` is refused outright rather than redacted, but the
        // redactor still has to hold if that refusal ever moves.
        let password: &[&[&str]] = &[
            &["login", "-p", "s3cret", "reg.io"],
            &["login", "-ps3cret", "reg.io"],
            &["login", "--password=s3cret", "reg.io"],
        ];
        assert_eq!(leaks(password, &["-p", "--password"]), Vec::<String>::new());
    }

    /// What must stay readable. A trail that redacts the query as well as
    /// the payload answers nothing, and these are the words a reader
    /// actually needs: which filter, which port, which image.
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
        // '=' inside non-env words is left alone
        assert_eq!(redact("--filter=P /data"), "--filter=P /data");
        // sh_quote's leading apostrophe must not defeat redaction
        assert_eq!(
            redact("run -e 'DB_PASSWORD=s3cret' web"),
            "run -e 'DB_PASSWORD=*** web"
        );
    }
}
