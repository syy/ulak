//! `ulak volume copy`: one named Docker volume, from one server's daemon to
//! another's, for moving a project between servers.
//!
//! Ulak never moves server-owned data on its own (`docs/destinations.md`);
//! this is the explicit command for the one piece a move usually needs. It
//! takes the volume's real Docker name — a Compose volume `db` of project
//! `shop` is `shop_db` — and talks to two daemons that know nothing of each
//! other, so neither a project nor a configured host is involved.
//!
//! The bytes are a plain tar from a throwaway helper container on the
//! source (volume mounted read-only), piped through this machine into a
//! helper on the destination. They are not gzipped: both legs ride the
//! shared SSH connection, which already compresses (`ssh::LINK_OPTS`).
//! The helper image must already be on both servers; every helper run says
//! `--pull never`, so a missing image is a refusal before anything moves,
//! never a download.
//!
//! The destination is never left half-written. The archive lands in
//! `STAGE`, a directory inside the destination volume, and only after
//! BOTH ends exited 0 does a second step move it into place. A failed or
//! interrupted transfer therefore leaves the destination's own contents
//! as they were (a volume this run created is removed again). A source
//! that dies mid-stream can look like a clean end of archive to the
//! receiving tar, which is why success is never the receiving side's word
//! alone.
//!
//! A destination that does not exist is created with the source's labels.
//! Measured with Compose 5.5.0 on Docker 29.8.2: `compose up` over a volume
//! re-created with Compose's own labels says nothing, and over a bare
//! `docker volume create` of the same name it warns that the volume "already
//! exists but was not created by Docker Compose". Under `--to-name` the
//! labels still name the source's project and volume.
//!
//! Consent. A destination that already holds files, a destination some
//! running container mounts, and a source some running container mounts
//! (a copy taken while it is written may be inconsistent) each need it:
//! `--force` is the scripted consent, a terminal is asked (No by default),
//! and anything else is refused with the `--force` command to type. With
//! consent a non-empty destination is REPLACED, not merged: merging a
//! database directory into another one's files is a corrupt database.
//! Two spellings of one server are caught by the daemon's ID, not the
//! host string, so a volume is never copied onto itself; a side that does
//! not report its ID could be the other one, so the same name is refused.
//!
//! Supervision. The facts are bounded scripts (`Ssh::run_script`). The
//! transfer and the promotion are not given a deadline: they last as long
//! as the volume is large, which no constant can know. Unlike the
//! foreground streams `proc.rs` exempts, nothing is on screen meanwhile,
//! so the command says before it starts that it runs until done and that
//! Ctrl-C stops it. Its protection is `ConnectTimeout` on the way in, the
//! connection's keepalives once bytes flow, and Ctrl-C, which is caught
//! from just before the destination is created (after the consent prompt)
//! so the cleanup below still runs. Either end failing
//! kills the other, and the two streaming helpers are named so the
//! cleanup can remove them even when their client could not stop them.
//!
//! What a busybox tar carries, measured with busybox 1.38.0 on Docker
//! 29.8.2 by copying a volume and diffing `stat -c '%n %a %u:%g %F %Y %h'`
//! of every path: contents, modes including setuid, numeric owners (also
//! of the volume root), symlinks (dangling too), hard links, FIFOs, empty
//! directories, and file modification times. Not the modification times
//! of directories and symlinks, and not extended attributes or ACLs; a
//! volume that relies on them needs `--image` naming an image whose `tar`
//! keeps them.

use std::collections::BTreeMap;
use std::process::{Child, ExitCode, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};

use crate::docker::{Remote, Tty, remote_line};
use crate::ssh::sh_quote;
use crate::ui::{self, Fail, fail};

/// Already used by `clean` and seeded in CI; one image to keep, not two.
pub const DEFAULT_IMAGE: &str = "busybox";

/// Where the archive lands inside the destination volume before it is
/// moved into place. Ignored when judging whether a volume is empty: only
/// an interrupted copy of ours leaves it behind.
const STAGE: &str = ".ulak-copy-incoming";

/// `$1` is the mounted volume. Prints up to five top-level names as
/// `entry=` lines, nothing for an empty volume, and exits 3 when the
/// directory cannot be listed: "could not look" must never read as empty.
const PROBE: &str = r#"l=$(ls -A "$1") || exit 3
[ -n "$l" ] || exit 0
printf '%s\n' "$l" | grep -vxF .ulak-copy-incoming | head -n 5 | sed 's/^/entry=/'
exit 0"#;

/// `$1` is the mounted destination; the archive arrives on stdin. A stage
/// left by an interrupted copy is ours and goes first. So does one the
/// SOURCE carried (an interrupted copy into it): left inside this stage,
/// `PROMOTE` would try to move it onto the stage itself. It is removed
/// after extraction rather than excluded from the source's tar, because
/// `--exclude` matching differs between tars (`--image`): bsdtar 3.5.3
/// given `--exclude=./.ulak-copy-incoming` also dropped a nested
/// `sub/.ulak-copy-incoming`, which is the volume's own data.
const SINK: &str = r#"rm -rf "$1/.ulak-copy-incoming" && mkdir "$1/.ulak-copy-incoming" && tar -xf - -C "$1/.ulak-copy-incoming" && rm -rf "$1/.ulak-copy-incoming/.ulak-copy-incoming""#;

/// `$1` is the mounted destination, `$2` is `replace` or `keep`. With
/// `replace` every top-level entry but the stage is removed first; with
/// `keep` any such entry is a refusal (something wrote there during the
/// copy). Then the stage's entries are renamed up — one filesystem, so no
/// byte is copied twice — and the volume root takes the stage's owner and
/// mode, which tar set from the archive's `./`: a Postgres data directory
/// is the volume root, and refuses to start unless it is 999:999 and 0700.
/// (`stat -f` is BSD's spelling, for the unit tests on macOS; chown before
/// chmod, since chown clears setuid bits.) Names go through `./` and the stage path, never
/// bare, so one that starts with `-` is not read as an option.
const PROMOTE: &str = r#"set -e
cd "$1"
s=.ulak-copy-incoming
for f in * .[!.]* ..?*; do
  if [ ! -e "$f" ] && [ ! -L "$f" ]; then continue; fi
  if [ "$f" = "$s" ]; then continue; fi
  if [ "$2" = replace ]; then rm -rf "./$f"; else echo "$f appeared in the volume during the copy" >&2; exit 3; fi
done
for f in "$s"/* "$s"/.[!.]* "$s"/..?*; do
  if [ ! -e "$f" ] && [ ! -L "$f" ]; then continue; fi
  mv "$f" ./
done
o=$(stat -c %u:%g "$s" 2>/dev/null || stat -f %u:%g "$s")
m=$(stat -c %a "$s" 2>/dev/null || stat -f %Lp "$s")
chown "$o" .
chmod "$m" .
rmdir "$s""#;

/// What was typed, before any of it is trusted.
#[derive(Debug, Clone)]
pub struct Request {
    pub volume: String,
    pub from: String,
    pub to: String,
    pub to_name: Option<String>,
    pub force: bool,
    pub image: String,
}

/// The validated copy: two destinations, two volume names, one image.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Names {
    from: String,
    to: String,
    source: String,
    target: String,
    image: String,
    /// `--to-name` as typed, for the commands a refusal spells.
    to_name: Option<String>,
}

pub fn run(req: &Request, globals: &[String]) -> Result<ExitCode> {
    if !globals.is_empty() {
        return Err(
            fail!("Compose flags do not apply to `ulak volume copy`: {}", globals.join(" "))
                .now("name the volume by its Docker name instead, e.g. shop_db for volume db of project shop")
                .now(format!("run it without them: {}", spelled(&names(req)?, false)))
                .into_err(),
        );
    }
    let n = names(req)?;
    // No project is involved, so its trail would be nobody's; the copy gets
    // its own, as the service does.
    crate::audit::set_context("volume");
    let src = Remote::to(&n.from)?;
    let dst = Remote::to(&n.to)?;
    ui::info(&format!(
        "{} on {}  →  {} on {}",
        n.source, n.from, n.target, n.to
    ));
    let src_facts = facts(&src, &n.source, &n.image, false)?;
    let dst_facts = facts(&dst, &n.target, &n.image, true)?;
    let plan = preflight(&n, &src_facts, &dst_facts).map_err(Fail::into_err)?;
    for warning in &plan.warnings {
        ui::warn(warning);
    }
    if !plan.concerns.is_empty() {
        if req.force {
            for concern in &plan.concerns {
                ui::warn(&format!("--force: {}", concern.describe(&n)));
            }
        } else if !ui::confirm(&question(&plan.concerns, &n))? {
            return Err(refusal(&plan.concerns, &n).into_err());
        }
    }
    // From here Ctrl-C must not kill this process before it has cleaned
    // up: the terminal's SIGINT reaches both ssh children anyway, and the
    // flag makes a signal sent to this process alone stop them too. Before
    // the create, so a Ctrl-C right after it cannot leave an empty volume
    // carrying the source's Compose labels: `supervise` sees the flag on
    // its first poll, and `abandon` removes what this run created. After
    // the consent prompt, where Ctrl-C must still mean No.
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(signal, Arc::clone(&stop)).map_err(|e| {
            fail!("cannot watch for Ctrl-C ({e}), so an interrupted copy could not clean up")
                .now(format!(
                    "run it again: {}",
                    spelled(&n, !plan.concerns.is_empty())
                ))
                .into_err()
        })?;
    }
    if plan.create {
        let (line, _) = remote_line(&create_args(&n.target, &plan.labels), None, &[]);
        if let Err(e) = dst
            .ssh
            .run_checked(&line, &format!("creating volume {}", n.target))
        {
            if !stop.load(Ordering::Relaxed) {
                return Err(e);
            }
            // The terminal's Ctrl-C reached that ssh too, so whether the
            // volume was created is unknown; if it was, it is ours.
            return Err(interrupted_create(&dst, &n, &plan));
        }
    }
    ui::dim(&format!(
        "streaming {} until all of it has crossed (Ctrl-C stops and leaves {} as it was)",
        n.source, n.target
    ));
    let helpers = Helpers::new();
    let statuses = transfer(&src, &dst, &n, &helpers, &stop)?;
    let interrupted = stop.load(Ordering::Relaxed);
    if interrupted || !(statuses.0.success() && statuses.1.success()) {
        let ends = Ends {
            src: &src,
            dst: &dst,
        };
        return Err(abandon(&ends, &n, &plan, &helpers, interrupted, statuses));
    }
    let (mut cmd, redacted) = dst.spell(
        &promote_args(&n.target, &n.image, plan.replace),
        None,
        Tty::Never,
        &[],
    );
    cmd.stdin(Stdio::null());
    let status = cmd
        .status()
        .context("cannot spawn ssh to move the copy into place")?;
    crate::passthrough::record_ssh_audit(&cmd, &redacted, status.code());
    if !status.success() {
        return Err(fail!(
            "moving the copy into place in {} on {} failed ({})",
            n.target,
            n.to,
            exit_text(status)
        )
        .now(format!(
            "{} on {} is untouched; {} may be incomplete — copy again: {}",
            n.source,
            n.from,
            n.target,
            spelled(&n, true)
        ))
        .into_err());
    }
    ui::ok(&format!(
        "copied {} on {} to {} on {}",
        n.source, n.from, n.target, n.to
    ));
    Ok(ExitCode::SUCCESS)
}

/// Docker's own volume-name rule: `[a-zA-Z0-9][a-zA-Z0-9_.-]*`. Strict on
/// purpose — it also keeps the name from ever being an option, a path or
/// a `:mode` suffix inside `-v NAME:/v`.
fn validate_volume(flag: &str, raw: &str) -> Result<String> {
    let mut bytes = raw.bytes();
    let ok = bytes.next().is_some_and(|b| b.is_ascii_alphanumeric())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if ok {
        return Ok(raw.to_string());
    }
    Err(fail!("{flag} {raw:?} is not a Docker volume name")
        .now("a volume name starts with a letter or digit and continues with letters, digits, _ . or -")
        .now("list the server's volumes: ssh <ssh-host> docker volume ls")
        .into_err())
}

/// An image reference, refused when it could be read as an option or
/// carries anything a reference cannot.
fn validate_image(raw: &str) -> Result<String> {
    let ok = !raw.is_empty()
        && !raw.starts_with('-')
        && raw.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b':' | b'@')
        });
    if ok {
        return Ok(raw.to_string());
    }
    Err(fail!("--image {raw:?} is not an image reference")
        .now(format!(
            "name an image both servers already have, e.g. --image {DEFAULT_IMAGE}"
        ))
        .into_err())
}

/// Everything about the request that can be judged without a connection.
fn names(req: &Request) -> Result<Names> {
    let from = crate::config::validate_dest_flag("--from", &req.from)?;
    let to = crate::config::validate_dest_flag("--to", &req.to)?;
    let source = validate_volume("VOLUME", &req.volume)?;
    let target = match &req.to_name {
        Some(name) => validate_volume("--to-name", name)?,
        None => source.clone(),
    };
    let image = validate_image(&req.image)?;
    if from == to && source == target {
        return Err(fail!("--from and --to are both {from}, and the volume keeps its name")
            .now(format!(
                "copy it under another name on the same server: ulak volume copy {} --from {f} --to {f} --to-name <new-name>",
                sh_quote(&source),
                f = sh_quote(&from)
            ))
            .now("or give the other server as --to")
            .into_err());
    }
    Ok(Names {
        from,
        to,
        source,
        target,
        image,
        to_name: req.to_name.clone(),
    })
}

/// The command as the user would type it again, every value quoted.
fn spelled(n: &Names, force: bool) -> String {
    let mut words = vec![
        "ulak volume copy".to_string(),
        sh_quote(&n.source),
        format!("--from {}", sh_quote(&n.from)),
        format!("--to {}", sh_quote(&n.to)),
    ];
    if let Some(name) = &n.to_name {
        words.push(format!("--to-name {}", sh_quote(name)));
    }
    if n.image != DEFAULT_IMAGE {
        words.push(format!("--image {}", sh_quote(&n.image)));
    }
    if force {
        words.push("--force".into());
    }
    words.join(" ")
}

// ─── facts ──────────────────────────────────────────────────────────

/// What one server said about the volume, the helper image and its daemon.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Facts {
    /// `docker info` answered.
    docker: bool,
    /// The daemon's ID: two host spellings, one daemon, is one server.
    daemon: String,
    volume: Option<Volume>,
    /// Running containers mounting the volume; `None` when `docker ps`
    /// could not say, which is not the same as nobody.
    users: Option<Vec<String>>,
    image: bool,
    /// Top-level names inside an existing volume (at most five), when
    /// asked for; `Some(Err(()))` when the helper could not look.
    contents: Option<std::result::Result<Vec<String>, ()>>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Volume {
    driver: String,
    labels: BTreeMap<String, String>,
}

/// One bounded script answering every question about one side, so a
/// server costs one round trip. Lines are `key=value`; `parse_facts`
/// reads them. Contents are looked at only through the helper image, and
/// only for a volume that exists: `docker run -v NAME:…` creates a
/// missing one, and looking must not create.
fn facts_script(volume: &str, image: &str, probe: bool) -> String {
    let template = r#"if id=$(docker info --format '{{.ID}}' 2>/dev/null); then
  echo docker=up
  printf 'daemon=%s\n' "$id"
else
  echo docker=down
  exit 0
fi
vol=
if driver=$(docker volume inspect --format '{{.Driver}}' __VOLUME__ 2>/dev/null); then
  vol=yes
  printf 'driver=%s\n' "$driver"
  printf 'labels=%s\n' "$(docker volume inspect --format '{{json .Labels}}' __VOLUME__ 2>/dev/null)"
fi
if users=$(docker ps --filter volume=__VOLUME__ --format '{{.Names}}' 2>/dev/null); then
  echo ps=ok
  printf '%s\n' "$users" | sed -n 's/^./user=&/p'
fi
img=
if docker image inspect __IMAGE__ >/dev/null 2>&1; then img=yes; echo image=yes; fi
"#;
    let mut script = template
        .replace("__VOLUME__", &sh_quote(volume))
        .replace("__IMAGE__", &sh_quote(image));
    if probe {
        let look = words(&docker_line(&probe_args(volume, image)));
        script.push_str(&format!(
            r#"if [ -n "$vol" ] && [ -n "$img" ]; then
  if out=$({look}); then echo probe=ok; [ -z "$out" ] || printf '%s\n' "$out"; else echo probe=failed; fi
fi
"#
        ));
    }
    script
}

/// Read per line from bytes: an `entry=` line carries a file name, which
/// need not be UTF-8. Such a line is kept, its bytes escaped for display,
/// because dropping it would read a non-empty destination as empty and
/// replace it without consent.
fn parse_facts(stdout: &[u8], probed: bool) -> Facts {
    let mut f = Facts::default();
    let mut users = Vec::new();
    let mut ps = false;
    let mut probe: Option<bool> = None;
    let mut entries = Vec::new();
    for raw in stdout.split(|&b| b == b'\n') {
        // `str::lines`' rule, kept: a trailing `\r` is not the value's.
        let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
        let line = match std::str::from_utf8(raw) {
            Ok(text) => std::borrow::Cow::Borrowed(text),
            Err(_) => std::borrow::Cow::Owned(raw.escape_ascii().to_string()),
        };
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key {
            "docker" => f.docker = value == "up",
            "daemon" => f.daemon = value.to_string(),
            "driver" => f.volume.get_or_insert_with(Volume::default).driver = value.to_string(),
            "labels" => {
                f.volume.get_or_insert_with(Volume::default).labels =
                    serde_json::from_str::<Option<BTreeMap<String, String>>>(value)
                        .ok()
                        .flatten()
                        .unwrap_or_default()
            }
            "ps" => ps = value == "ok",
            "user" => users.push(value.to_string()),
            "image" => f.image = value == "yes",
            "probe" => probe = Some(value == "ok"),
            "entry" => entries.push(value.to_string()),
            _ => {}
        }
    }
    f.users = ps.then_some(users);
    if probed && f.volume.is_some() && f.image {
        f.contents = Some(match probe {
            Some(true) => Ok(entries),
            _ => Err(()),
        });
    }
    f
}

fn facts(remote: &Remote, volume: &str, image: &str, probe: bool) -> Result<Facts> {
    let out = remote.ssh.run_checked(
        &facts_script(volume, image, probe),
        &format!("checking volume {volume}"),
    )?;
    Ok(parse_facts(&out.stdout, probe))
}

// ─── decision ───────────────────────────────────────────────────────

/// Something the copy may only do with consent.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Concern {
    SourceInUse(Vec<String>),
    TargetInUse(Vec<String>),
    TargetNotEmpty(Vec<String>),
}

impl Concern {
    fn describe(&self, n: &Names) -> String {
        match self {
            Concern::SourceInUse(users) => format!(
                "running containers on {} use {} ({}); a copy taken while they write may be inconsistent",
                n.from,
                n.source,
                users.join(", ")
            ),
            Concern::TargetInUse(users) => format!(
                "running containers on {} use {} ({}); its contents would change under them",
                n.to,
                n.target,
                users.join(", ")
            ),
            Concern::TargetNotEmpty(entries) => format!(
                "{} on {} is not empty ({}{}); its contents would be replaced, not merged",
                n.target,
                n.to,
                entries.join(", "),
                // The probe lists at most five.
                if entries.len() >= 5 { ", …" } else { "" }
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Plan {
    /// The target does not exist yet and is created with the source's labels.
    create: bool,
    labels: BTreeMap<String, String>,
    /// The target holds files, which the copy replaces.
    replace: bool,
    concerns: Vec<Concern>,
    warnings: Vec<String>,
}

/// What the facts allow: a refusal, or a plan with its open concerns.
fn preflight(n: &Names, src: &Facts, dst: &Facts) -> std::result::Result<Plan, Fail> {
    for (host, side) in [(&n.from, src), (&n.to, dst)] {
        if !side.docker {
            return Err(fail!("Docker on {host} did not answer").now(format!(
                "check that server: ulak doctor --host {}",
                sh_quote(host)
            )));
        }
    }
    if n.source == n.target {
        // An ID either side did not report proves nothing, and guessing
        // "different" would copy a volume onto itself: the stage lands
        // inside the source, and `replace` empties it.
        for (host, side) in [(&n.from, src), (&n.to, dst)] {
            if side.daemon.trim().is_empty() {
                return Err(fail!(
                    "Docker on {host} did not report its daemon ID, so {} and {} cannot be shown to be different servers, and the volume keeps its name",
                    n.from,
                    n.to
                )
                .now(format!(
                    "check it: ssh {} docker info --format '{{{{.ID}}}}'",
                    sh_quote(host)
                ))
                .now("or copy it under another name with --to-name <new-name>"));
            }
        }
        if src.daemon.trim() == dst.daemon.trim() {
            return Err(fail!(
                "{} and {} reach the same Docker daemon, and the volume keeps its name",
                n.from,
                n.to
            )
            .now("copy it under another name with --to-name <new-name>, or give a different server as --to"));
        }
    }
    let Some(volume) = &src.volume else {
        return Err(fail!("there is no volume {} on {}", n.source, n.from)
            .now(format!(
                "list its volumes: ssh {} docker volume ls",
                sh_quote(&n.from)
            ))
            .now("a Compose volume's Docker name is <project>_<name>, e.g. shop_db"));
    };
    for (host, side) in [(&n.from, src), (&n.to, dst)] {
        if !side.image {
            return Err(fail!(
                "the helper image {} is not on {host}, and Ulak never pulls it for you",
                n.image
            )
            .now(format!(
                "pull it there: ssh {} docker pull {}",
                sh_quote(host),
                sh_quote(&n.image)
            ))
            .now("or name an image both servers have, with --image"));
        }
    }
    let mut concerns = Vec::new();
    for (host, side, name) in [(&n.from, src, &n.source), (&n.to, dst, &n.target)] {
        if side.users.is_none() {
            return Err(
                fail!("could not ask Docker on {host} which containers use {name}").now(format!(
                    "ask it by hand: ssh {} docker ps --filter volume={}",
                    sh_quote(host),
                    sh_quote(name)
                )),
            );
        }
    }
    if let Some(users) = src.users.as_ref().filter(|u| !u.is_empty()) {
        concerns.push(Concern::SourceInUse(users.clone()));
    }
    let mut replace = false;
    if dst.volume.is_some() {
        if let Some(users) = dst.users.as_ref().filter(|u| !u.is_empty()) {
            concerns.push(Concern::TargetInUse(users.clone()));
        }
        match &dst.contents {
            Some(Ok(entries)) if entries.is_empty() => {}
            Some(Ok(entries)) => {
                replace = true;
                concerns.push(Concern::TargetNotEmpty(entries.clone()));
            }
            _ => {
                return Err(fail!(
                    "could not look inside {} on {}, so it cannot be shown to be empty",
                    n.target,
                    n.to
                )
                .now(format!(
                    "look by hand: ssh {} docker run --rm -v {}:/v:ro {} ls -A /v",
                    sh_quote(&n.to),
                    sh_quote(&n.target),
                    sh_quote(&n.image)
                )));
            }
        }
    }
    let create = dst.volume.is_none();
    let mut warnings = Vec::new();
    if create && !volume.driver.is_empty() && volume.driver != "local" {
        warnings.push(format!(
            "{} uses the {} volume driver; {} is created with Docker's default local driver",
            n.source, volume.driver, n.target
        ));
    }
    Ok(Plan {
        create,
        labels: if create {
            volume.labels.clone()
        } else {
            BTreeMap::new()
        },
        replace,
        concerns,
        warnings,
    })
}

fn question(concerns: &[Concern], n: &Names) -> String {
    let said = concerns
        .iter()
        .map(|c| c.describe(n))
        .collect::<Vec<_>>()
        .join("; ");
    format!("{said}. Copy anyway?")
}

fn refusal(concerns: &[Concern], n: &Names) -> Fail {
    let mut f = fail!(
        "not copying {} to {}: {}",
        n.source,
        n.to,
        concerns
            .iter()
            .map(|c| c.describe(n))
            .collect::<Vec<_>>()
            .join("; ")
    );
    if concerns
        .iter()
        .any(|c| matches!(c, Concern::SourceInUse(_)))
    {
        f = f.now(format!(
            "stop what uses it first, e.g. env ULAK_HOST={} ulak docker compose stop",
            sh_quote(&n.from)
        ));
    }
    f.now(format!(
        "to copy anyway, consent explicitly: {}",
        spelled(n, true)
    ))
}

// ─── remote command lines ───────────────────────────────────────────

/// Every helper run: never a pull, never a network, and no log. Docker logs
/// an attached container's stdout through its log driver, so without
/// `--log-driver none` the source's whole archive is also written to the
/// old server's disk: measured on Docker 29.8.2 with json-file, a
/// 5,002,240-byte archive left a 9,295,234-byte log, and with `none` the
/// pipe still carried all 5,002,240 bytes.
fn helper(mount: String, image: &str) -> Vec<String> {
    [
        "run",
        "--rm",
        "--pull",
        "never",
        "--network",
        "none",
        "--log-driver",
        "none",
        "-v",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([mount, image.to_string()])
    .collect()
}

/// The two streaming helpers' container names, so a failed or interrupted
/// copy can remove them by name. A killed ssh client stops its remote
/// command over the link (SIGHUP, then SIGKILL), but a SIGKILLed `docker`
/// client never stops its container, and a plain ssh session sends
/// nothing at all — a source helper left behind holds the volume mounted.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Helpers {
    source: String,
    sink: String,
}

impl Helpers {
    fn new() -> Helpers {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos();
        let token = format!("ulak-volume-copy-{}-{nanos:x}", std::process::id());
        Helpers {
            source: format!("{token}-source"),
            sink: format!("{token}-sink"),
        }
    }
}

/// `--name NAME` right after `run --rm`.
fn named(mut args: Vec<String>, name: &str) -> Vec<String> {
    args.splice(2..2, ["--name".to_string(), name.to_string()]);
    args
}

fn probe_args(volume: &str, image: &str) -> Vec<String> {
    let mut args = helper(format!("{volume}:/v:ro"), image);
    args.extend(["sh", "-c", PROBE, "sh", "/v"].map(String::from));
    args
}

fn source_args(volume: &str, image: &str, name: &str) -> Vec<String> {
    let mut args = named(helper(format!("{volume}:/from:ro"), image), name);
    args.extend(["tar", "-cf", "-", "-C", "/from", "."].map(String::from));
    args
}

fn sink_args(volume: &str, image: &str, name: &str) -> Vec<String> {
    let mut args = named(helper(format!("{volume}:/to"), image), name);
    // `-i` after `--rm`: the archive arrives on stdin.
    args.insert(2, "-i".into());
    args.extend(["sh", "-c", SINK, "sh", "/to"].map(String::from));
    args
}

fn promote_args(volume: &str, image: &str, replace: bool) -> Vec<String> {
    let mut args = helper(format!("{volume}:/to"), image);
    let mode = if replace { "replace" } else { "keep" };
    args.extend(["sh", "-c", PROMOTE, "sh", "/to", mode].map(String::from));
    args
}

fn discard_args(volume: &str, image: &str) -> Vec<String> {
    let mut args = helper(format!("{volume}:/to"), image);
    args.extend(["rm", "-rf", &format!("/to/{STAGE}")].map(String::from));
    args
}

fn create_args(volume: &str, labels: &BTreeMap<String, String>) -> Vec<String> {
    let mut args = vec!["volume".to_string(), "create".to_string()];
    for (k, v) in labels {
        args.push("--label".into());
        args.push(format!("{k}={v}"));
    }
    args.push(volume.to_string());
    args
}

fn docker_line(args: &[String]) -> Vec<String> {
    std::iter::once("docker".to_string())
        .chain(args.iter().cloned())
        .collect()
}

/// One shell line, every element quoted.
fn words(argv: &[String]) -> String {
    argv.iter()
        .map(|a| sh_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

// ─── the transfer ───────────────────────────────────────────────────

/// Source helper's stdout into the destination helper's stdin, through a
/// pipe this process does not keep a copy of: if the receiving end dies,
/// the sending one must see it.
fn transfer(
    src: &Remote,
    dst: &Remote,
    n: &Names,
    helpers: &Helpers,
    stop: &AtomicBool,
) -> Result<(ExitStatus, ExitStatus)> {
    let send = source_args(&n.source, &n.image, &helpers.source);
    let receive = sink_args(&n.target, &n.image, &helpers.sink);
    // NEVER a TTY: a pty would translate bytes and corrupt the archive.
    let (mut src_cmd, src_redacted) = src.spell(&send, None, Tty::Never, &[]);
    src_cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut sender = src_cmd
        .spawn()
        .context("cannot spawn ssh for the source side")?;
    let Some(pipe) = sender.stdout.take() else {
        let _ = sender.kill();
        let _ = sender.wait();
        return Err(fail!("the source side's output could not be connected")
            .now(format!("run it again: {}", spelled(n, false)))
            .into_err());
    };
    let receiver = {
        // Scoped: the Command holds the pipe's read end until dropped.
        let (mut cmd, _) = dst.spell(&receive, None, Tty::Never, &[]);
        cmd.stdin(Stdio::from(pipe))
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        cmd.spawn()
    };
    let mut receiver = match receiver {
        Ok(child) => child,
        Err(e) => {
            let _ = sender.kill();
            let _ = sender.wait();
            return Err(e).context("cannot spawn ssh for the destination side");
        }
    };
    let waited = supervise(&mut sender, &mut receiver, stop);
    if waited.is_err() {
        for child in [&mut sender, &mut receiver] {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    let (sent, received) = waited?;
    crate::passthrough::record_ssh_audit(&src_cmd, &src_redacted, sent.code());
    let (dst_cmd, dst_redacted) = dst.spell(&receive, None, Tty::Never, &[]);
    crate::passthrough::record_ssh_audit(&dst_cmd, &dst_redacted, received.code());
    Ok((sent, received))
}

/// Wait for both ends; the first to fail takes the other down with it, and
/// so does a stop request (Ctrl-C reaching only this process).
fn supervise(a: &mut Child, b: &mut Child, stop: &AtomicBool) -> Result<(ExitStatus, ExitStatus)> {
    let (mut sa, mut sb) = (None, None);
    loop {
        if stop.load(Ordering::Relaxed) {
            let _ = a.kill();
            let _ = b.kill();
        }
        if sa.is_none() {
            sa = a.try_wait()?;
        }
        if sb.is_none() {
            sb = b.try_wait()?;
        }
        match (sa, sb) {
            (Some(x), Some(y)) => return Ok((x, y)),
            (Some(x), None) if !x.success() => {
                let _ = b.kill();
            }
            (None, Some(y)) if !y.success() => {
                let _ = a.kill();
            }
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// After a failed transfer: put the destination back as it was, and say
/// which end failed.
struct Ends<'a> {
    src: &'a Remote,
    dst: &'a Remote,
}

/// After a failed or interrupted transfer: remove both helpers, put the
/// destination back as it was, and say which end failed.
fn abandon(
    ends: &Ends,
    n: &Names,
    plan: &Plan,
    helpers: &Helpers,
    interrupted: bool,
    (sent, received): (ExitStatus, ExitStatus),
) -> anyhow::Error {
    let undo = if plan.create {
        create_undo(n)
    } else {
        discard_args(&n.target, &n.image)
    };
    // Best effort and silent: an exited `--rm` helper is already gone.
    let _ = ends.src.ssh.run_script(&remove_helper(&helpers.source));
    let line = format!(
        "{}\n{}",
        remove_helper(&helpers.sink),
        remote_line(&undo, None, &[]).0
    );
    let cleaned = ends
        .dst
        .ssh
        .run_script(&line)
        .map(|out| out.status.success())
        .unwrap_or(false);
    let what = if interrupted { "interrupted" } else { "failed" };
    let f = fail!(
        "copying {} {what} (source side {}, destination side {})",
        n.source,
        exit_text(sent),
        exit_text(received)
    );
    let f = if cleaned && plan.create {
        f.now(format!(
            "{} on {} was created for this copy and is removed again",
            n.target, n.to
        ))
    } else if cleaned {
        f.now(format!("{} on {} is as it was before", n.target, n.to))
    } else {
        f.now(format!(
            "remove the partial copy: ssh {} {}",
            sh_quote(&n.to),
            sh_quote(&words(&docker_line(&undo)))
        ))
    };
    // Consent given once (flag or prompt) is still needed the second time.
    let consented = !plan.concerns.is_empty();
    f.now(format!("then run it again: {}", spelled(n, consented)))
        .into_err()
}

/// Ctrl-C while the destination was being created: remove it, best
/// effort, since this run is the only one that just made it.
fn interrupted_create(dst: &Remote, n: &Names, plan: &Plan) -> anyhow::Error {
    let undo = create_undo(n);
    let removed = dst
        .ssh
        .run_script(&remote_line(&undo, None, &[]).0)
        .map(|out| out.status.success())
        .unwrap_or(false);
    let f = fail!(
        "copying {} interrupted while {} was being created on {}",
        n.source,
        n.target,
        n.to
    );
    let f = if removed {
        f.now(format!("{} on {} is removed again", n.target, n.to))
    } else {
        f.now(format!(
            "if it exists, remove it: ssh {} {}",
            sh_quote(&n.to),
            sh_quote(&words(&docker_line(&undo)))
        ))
    };
    f.now(format!(
        "then run it again: {}",
        spelled(n, !plan.concerns.is_empty())
    ))
    .into_err()
}

/// Remove a helper container by name, whether or not it still exists.
fn remove_helper(name: &str) -> String {
    format!(
        "{} >/dev/null 2>&1 || true",
        words(&docker_line(&["rm".into(), "-f".into(), name.to_string()]))
    )
}

fn create_undo(n: &Names) -> Vec<String> {
    vec!["volume".into(), "rm".into(), n.target.clone()]
}

fn exit_text(status: ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit {code}"),
        (None, Some(sig)) => format!("signal {sig}"),
        _ => "no exit status".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(volume: &str, from: &str, to: &str) -> Request {
        Request {
            volume: volume.into(),
            from: from.into(),
            to: to.into(),
            to_name: None,
            force: false,
            image: DEFAULT_IMAGE.into(),
        }
    }

    fn message(err: anyhow::Error) -> String {
        ui::flatten(&err)
    }

    fn n() -> Names {
        names(&req("shop_db", "old", "new")).unwrap()
    }

    /// A healthy side: Docker up, its own daemon, the helper present,
    /// nobody using the volume.
    fn side(daemon: &str, volume: bool) -> Facts {
        Facts {
            docker: true,
            daemon: daemon.into(),
            volume: volume.then(|| Volume {
                driver: "local".into(),
                labels: BTreeMap::from([("com.docker.compose.project".into(), "shop".into())]),
            }),
            users: Some(Vec::new()),
            image: true,
            contents: volume.then(|| Ok(Vec::new())),
        }
    }

    #[test]
    fn volume_names_follow_dockers_rule_and_nothing_else() {
        for ok in ["db", "shop_db", "a.b-c_d", "0data", "X"] {
            assert_eq!(validate_volume("VOLUME", ok).unwrap(), ok);
        }
        for bad in [
            "", "-v", "_db", ".db", "a b", "a/b", "a:ro", "a;rm", "$(x)", "a'b", "é", "/abs",
        ] {
            let err = message(validate_volume("VOLUME", bad).unwrap_err());
            assert!(err.contains("is not a Docker volume name"), "{bad}: {err}");
        }
    }

    #[test]
    fn images_that_could_be_options_or_shell_are_refused() {
        for ok in [
            "busybox",
            "alpine:3.20",
            "ghcr.io/x/y@sha256:ab12",
            "reg:5000/a/b",
        ] {
            assert_eq!(validate_image(ok).unwrap(), ok);
        }
        for bad in ["", "-v", "--privileged", "a b", "a;b", "$(x)"] {
            assert!(validate_image(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn hosts_are_validated_by_the_flag_they_came_from() {
        let err = message(names(&req("db", "-oProxyCommand=x", "new")).unwrap_err());
        assert!(
            err.starts_with("--from `-oProxyCommand=x` is not an SSH destination"),
            "{err}"
        );
        let err = message(names(&req("db", "old", "")).unwrap_err());
        assert!(
            err.starts_with("--to \"\" is not an SSH destination"),
            "{err}"
        );
        let err = message(names(&req("db", "old", "a b")).unwrap_err());
        assert!(err.contains("--to"), "{err}");
    }

    #[test]
    fn one_host_twice_needs_a_different_target_name() {
        let err = message(names(&req("db", "box", "box")).unwrap_err());
        assert!(err.contains("--from and --to are both box"), "{err}");
        assert!(err.contains("--to-name <new-name>"), "{err}");
        let mut r = req("db", "box", "box");
        r.to_name = Some("db_copy".into());
        let got = names(&r).unwrap();
        assert_eq!(
            (got.source.as_str(), got.target.as_str()),
            ("db", "db_copy")
        );
        // Naming the same volume again is still the same volume.
        r.to_name = Some("db".into());
        assert!(names(&r).is_err());
        // Two servers, one name: the ordinary move.
        let got = names(&req("db", "old", "new")).unwrap();
        assert_eq!(got.target, "db");
    }

    #[test]
    fn a_bad_target_name_is_refused_under_its_own_flag() {
        let mut r = req("db", "old", "new");
        r.to_name = Some("x:/etc".into());
        let err = message(names(&r).unwrap_err());
        assert!(err.starts_with("--to-name \"x:/etc\""), "{err}");
    }

    #[test]
    fn facts_round_trip_through_the_line_protocol() {
        let out = "docker=up\ndaemon=ABCD:EF\ndriver=local\n\
                   labels={\"com.docker.compose.project\":\"shop\",\"k\":\"a=b c\"}\n\
                   ps=ok\nuser=shop-db-1\nuser=shop-web-1\nimage=yes\nprobe=ok\nentry=PG_VERSION\nentry=.hidden\n";
        let f = parse_facts(out.as_bytes(), true);
        assert!(f.docker && f.image);
        assert_eq!(f.daemon, "ABCD:EF");
        let v = f.volume.unwrap();
        assert_eq!(v.driver, "local");
        assert_eq!(v.labels.get("k").map(String::as_str), Some("a=b c"));
        assert_eq!(f.users.unwrap(), ["shop-db-1", "shop-web-1"]);
        assert_eq!(
            f.contents,
            Some(Ok(vec!["PG_VERSION".into(), ".hidden".into()]))
        );
    }

    #[test]
    fn silence_is_never_read_as_a_safe_answer() {
        // No `ps=ok`: unknown users, not none.
        let f = parse_facts(b"docker=up\ndaemon=x\nimage=yes\n", false);
        assert_eq!(f.users, None);
        // An existing volume whose probe failed is unknown, not empty.
        let f = parse_facts(
            b"docker=up\ndriver=local\nlabels=null\nps=ok\nimage=yes\nprobe=failed\n",
            true,
        );
        assert_eq!(f.contents, Some(Err(())));
        assert!(f.volume.unwrap().labels.is_empty());
        // ...and a probe that never reported is unknown too.
        let f = parse_facts(b"docker=up\ndriver=local\nps=ok\nimage=yes\n", true);
        assert_eq!(f.contents, Some(Err(())));
        // A missing volume is not probed at all.
        let f = parse_facts(b"docker=up\nps=ok\nimage=yes\n", true);
        assert_eq!((f.volume, f.contents), (None, None));
        assert!(!parse_facts(b"docker=down\n", false).docker);
    }

    /// A file name is bytes, not text: a destination whose only entry is
    /// not UTF-8 is still not empty, and the name is shown escaped.
    #[test]
    fn a_non_utf8_entry_still_makes_the_destination_non_empty() {
        let out = b"docker=up\r\ndaemon=B\ndriver=local\nlabels=null\nps=ok\nimage=yes\nprobe=ok\nentry=caf\xe9\n";
        let dst = parse_facts(out, true);
        assert_eq!(dst.contents, Some(Ok(vec!["caf\\xe9".to_string()])));
        assert_eq!(dst.daemon, "B", "the other lines still read as text");
        assert!(dst.docker, "a trailing \\r is not part of the value");
        let plan = preflight(&n(), &side("A", true), &dst).unwrap();
        assert!(plan.replace);
        assert_eq!(
            plan.concerns,
            vec![Concern::TargetNotEmpty(vec!["caf\\xe9".into()])]
        );
    }

    #[test]
    fn a_fresh_target_is_created_with_the_source_labels_and_no_questions() {
        let plan = preflight(&n(), &side("A", true), &side("B", false)).unwrap();
        assert!(plan.create && !plan.replace);
        assert!(plan.concerns.is_empty());
        assert_eq!(
            plan.labels
                .get("com.docker.compose.project")
                .map(String::as_str),
            Some("shop")
        );
    }

    #[test]
    fn an_existing_empty_target_is_filled_without_recreating_it() {
        let plan = preflight(&n(), &side("A", true), &side("B", true)).unwrap();
        assert!(!plan.create && !plan.replace && plan.concerns.is_empty());
        assert!(plan.labels.is_empty(), "labels belong only to a new volume");
    }

    #[test]
    fn a_non_empty_or_used_target_and_a_used_source_need_consent() {
        let mut dst = side("B", true);
        dst.contents = Some(Ok(vec!["PG_VERSION".into()]));
        dst.users = Some(vec!["shop-db-1".into()]);
        let mut src = side("A", true);
        src.users = Some(vec!["shop-db-1".into()]);
        let plan = preflight(&n(), &src, &dst).unwrap();
        assert!(plan.replace);
        assert_eq!(
            plan.concerns,
            [
                Concern::SourceInUse(vec!["shop-db-1".into()]),
                Concern::TargetInUse(vec!["shop-db-1".into()]),
                Concern::TargetNotEmpty(vec!["PG_VERSION".into()]),
            ]
        );
        let refused = ui::flatten(&refusal(&plan.concerns, &n()).into_err());
        assert!(refused.contains("not copying shop_db to new"), "{refused}");
        assert!(refused.contains("replaced, not merged"), "{refused}");
        assert!(
            refused.contains("ulak volume copy shop_db --from old --to new --force"),
            "{refused}"
        );
        assert!(
            refused.contains("env ULAK_HOST=old ulak docker compose stop"),
            "{refused}"
        );
        assert!(question(&plan.concerns, &n()).ends_with("Copy anyway?"));
    }

    #[test]
    fn the_force_command_keeps_every_flag_as_typed() {
        let mut r = req("shop_db", "me@old", "new");
        r.to_name = Some("db2".into());
        r.image = "alpine:3.20".into();
        let got = spelled(&names(&r).unwrap(), true);
        assert_eq!(
            got,
            "ulak volume copy shop_db --from me@old --to new --to-name db2 --image alpine:3.20 --force"
        );
    }

    #[test]
    fn refusals_before_anything_moves() {
        let cases: Vec<(Facts, Facts, &str)> = vec![
            (
                Facts::default(),
                side("B", false),
                "Docker on old did not answer",
            ),
            (
                side("A", true),
                Facts::default(),
                "Docker on new did not answer",
            ),
            (
                side("A", false),
                side("B", false),
                "there is no volume shop_db on old",
            ),
            (
                side("A", true),
                side("A", false),
                "reach the same Docker daemon",
            ),
            (
                Facts {
                    image: false,
                    ..side("A", true)
                },
                side("B", false),
                "busybox is not on old",
            ),
            (
                side("A", true),
                Facts {
                    image: false,
                    ..side("B", false)
                },
                "busybox is not on new",
            ),
            (
                Facts {
                    users: None,
                    ..side("A", true)
                },
                side("B", false),
                "which containers use shop_db",
            ),
            (
                side("A", true),
                Facts {
                    contents: Some(Err(())),
                    ..side("B", true)
                },
                "cannot be shown to be empty",
            ),
            (
                side("A", true),
                Facts {
                    contents: None,
                    ..side("B", true)
                },
                "cannot be shown to be empty",
            ),
        ];
        assert!(!cases.is_empty());
        for (src, dst, want) in cases {
            let err = preflight(&n(), &src, &dst).unwrap_err();
            let text = ui::flatten(&err.into_err());
            assert!(text.contains(want), "{want}: {text}");
            assert!(
                text.contains(" — now: "),
                "every refusal has a next step: {text}"
            );
        }
        // The same daemon is fine when the copy gets another name.
        let mut r = req("shop_db", "old", "new");
        r.to_name = Some("shop_db_copy".into());
        assert!(preflight(&names(&r).unwrap(), &side("A", true), &side("A", false)).is_ok());
    }

    /// An ID a side did not report could be the other side's: under the
    /// same name that is a copy onto itself, so it is refused; under
    /// another name nothing is at stake.
    #[test]
    fn an_unknown_daemon_id_is_never_read_as_another_server() {
        let cases = [
            ("", "B", "old"),
            ("A", "", "new"),
            ("", "", "old"),
            (" ", "B", "old"),
        ];
        assert!(!cases.is_empty());
        for (a, b, silent) in cases {
            let err = preflight(&n(), &side(a, true), &side(b, false)).unwrap_err();
            let text = ui::flatten(&err.into_err());
            assert!(
                text.starts_with(&format!(
                    "Docker on {silent} did not report its daemon ID, so old and new cannot be shown to be different servers"
                )),
                "{a:?} {b:?}: {text}"
            );
            assert!(
                text.contains(&format!("ssh {silent} docker info --format '{{{{.ID}}}}'")),
                "{text}"
            );
            assert!(text.contains("--to-name <new-name>"), "{text}");

            let mut r = req("shop_db", "old", "new");
            r.to_name = Some("shop_db_copy".into());
            assert!(
                preflight(&names(&r).unwrap(), &side(a, true), &side(b, false)).is_ok(),
                "{a:?} {b:?}: another name cannot be the same volume"
            );
        }
        assert!(preflight(&n(), &side("A", true), &side("B", false)).is_ok());
    }

    #[test]
    fn a_non_local_driver_is_named_before_the_copy_changes_it() {
        let mut src = side("A", true);
        if let Some(v) = src.volume.as_mut() {
            v.driver = "nfs".into();
        }
        let plan = preflight(&n(), &src, &side("B", false)).unwrap();
        assert_eq!(plan.warnings.len(), 1);
        assert!(plan.warnings[0].contains("nfs"), "{:?}", plan.warnings);
    }

    #[test]
    fn every_helper_run_refuses_to_pull_and_has_no_network_or_log() {
        for args in [
            probe_args("v", "busybox"),
            source_args("v", "busybox", "h-source"),
            sink_args("v", "busybox", "h-sink"),
            promote_args("v", "busybox", true),
            discard_args("v", "busybox"),
        ] {
            let line = words(&args);
            assert!(line.starts_with("run --rm "), "{line}");
            assert!(
                line.contains("--pull never --network none --log-driver none -v v:/"),
                "{line}"
            );
        }
        assert_eq!(
            words(&source_args("shop_db", "busybox", "h-source")),
            "run --rm --name h-source --pull never --network none --log-driver none \
             -v shop_db:/from:ro busybox tar -cf - -C /from ."
        );
        let sink = words(&sink_args("db", "busybox", "h-sink"));
        assert!(
            sink.starts_with("run --rm -i --name h-sink --pull never"),
            "{sink}"
        );
        assert!(sink.ends_with("' sh /to"), "{sink}");
        assert!(words(&promote_args("db", "i", false)).ends_with(" sh /to keep"));
    }

    /// The streaming helpers carry names unique to this run, and cleanup
    /// removes them by name without caring whether they still exist.
    #[test]
    fn streaming_helpers_are_named_per_run_and_removed_quietly() {
        let h = Helpers::new();
        assert!(h.source.starts_with("ulak-volume-copy-") && h.source.ends_with("-source"));
        assert_eq!(
            h.sink.strip_suffix("-sink"),
            h.source.strip_suffix("-source")
        );
        assert_eq!(
            remove_helper("ulak-volume-copy-1-a-sink"),
            "docker rm -f ulak-volume-copy-1-a-sink >/dev/null 2>&1 || true"
        );
    }

    #[test]
    fn labels_travel_as_quoted_argv_in_a_stable_order() {
        let labels = BTreeMap::from([
            ("z".to_string(), "last".to_string()),
            (
                "com.docker.compose.project".to_string(),
                "it's mine".to_string(),
            ),
        ]);
        let (line, _) = remote_line(&create_args("shop_db", &labels), None, &[]);
        assert_eq!(
            line,
            "docker volume create --label 'com.docker.compose.project=it'\\''s mine' --label 'z=last' shop_db"
        );
    }

    #[test]
    fn the_facts_script_quotes_names_and_only_looks_inside_when_asked() {
        let script = facts_script("shop_db", "reg:5000/bb", false);
        assert!(script.contains("docker volume inspect --format '{{.Driver}}' shop_db"));
        assert!(script.contains("docker image inspect reg:5000/bb"));
        assert!(!script.contains("docker run"), "{script}");
        let script = facts_script("shop_db", "busybox", true);
        assert!(
            script.contains(
                "$(docker run --rm --pull never --network none --log-driver none -v shop_db:/v:ro busybox sh -c '"
            ),
            "{script}"
        );
        assert!(!script.contains("__VOLUME__") && !script.contains("__IMAGE__"));
    }

    /// The facts script is real shell: run it with a stub `docker` on
    /// PATH and read back what it reports.
    #[test]
    fn the_facts_script_reports_through_a_stub_docker() {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("docker");
        std::fs::write(
            &stub,
            "#!/bin/sh\ncase \"$1 $2\" in\n\
             'info --format') echo DAEMON1 ;;\n\
             'volume inspect') case \"$4\" in *json*) echo '{\"a\":\"b\"}' ;; *) echo local ;; esac ;;\n\
             'ps --filter') echo web-1; echo db-1 ;;\n\
             'image inspect') exit 0 ;;\n\
             'run --rm') printf 'entry=one\\nentry=two\\n' ;;\n\
             *) exit 9 ;;\nesac\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            dir.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = std::process::Command::new("sh")
            .args(["-c", &facts_script("v", "busybox", true)])
            .env("PATH", path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let f = parse_facts(&out.stdout, true);
        assert_eq!(f.daemon, "DAEMON1");
        assert_eq!(f.users, Some(vec!["web-1".into(), "db-1".into()]));
        assert_eq!(f.contents, Some(Ok(vec!["one".into(), "two".into()])));
        assert_eq!(
            f.volume.unwrap().labels.get("a").map(String::as_str),
            Some("b")
        );
    }

    fn sh(script: &str, args: &[&str]) -> std::process::Output {
        std::process::Command::new("sh")
            .arg("-c")
            .arg(script)
            .arg("sh")
            .args(args)
            .output()
            .unwrap()
    }

    #[test]
    fn the_probe_lists_names_ignores_our_stage_and_never_reads_failure_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_str().unwrap();
        let out = sh(PROBE, &[d]);
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "", "empty is silence");
        std::fs::create_dir(dir.path().join(STAGE)).unwrap();
        assert_eq!(String::from_utf8_lossy(&sh(PROBE, &[d]).stdout), "");
        std::fs::write(dir.path().join(".env"), "x").unwrap();
        assert_eq!(
            String::from_utf8_lossy(&sh(PROBE, &[d]).stdout),
            "entry=.env\n"
        );
        let missing = dir.path().join("nope");
        let out = sh(PROBE, &[missing.to_str().unwrap()]);
        assert_eq!(out.status.code(), Some(3), "{out:?}");
    }

    /// Lay out a volume with old contents and a finished stage.
    fn staged(old: bool) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        if old {
            std::fs::write(root.join("stale"), "old").unwrap();
            std::fs::write(root.join(".old-dot"), "old").unwrap();
            std::fs::write(root.join("-rf"), "old").unwrap();
            std::fs::create_dir(root.join("data")).unwrap();
            std::fs::write(root.join("data/old"), "old").unwrap();
        }
        let stage = root.join(STAGE);
        std::fs::create_dir_all(stage.join("data/empty")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stage, std::fs::Permissions::from_mode(0o750)).unwrap();
        std::fs::write(stage.join("data/new"), "new").unwrap();
        std::fs::write(stage.join(".env"), "dot").unwrap();
        std::fs::write(stage.join("-n"), "dash").unwrap();
        std::fs::write(stage.join("..x"), "dots").unwrap();
        std::os::unix::fs::symlink("data/new", stage.join("link")).unwrap();
        std::os::unix::fs::symlink("missing", stage.join("dangling")).unwrap();
        dir
    }

    fn listing(root: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(root)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn promote_replaces_old_contents_with_exactly_the_copy() {
        let dir = staged(true);
        let root = dir.path();
        let out = sh(PROMOTE, &[root.to_str().unwrap(), "replace"]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            listing(root),
            ["-n", "..x", ".env", "dangling", "data", "link"]
        );
        assert_eq!(std::fs::read(root.join("data/new")).unwrap(), b"new");
        assert!(!root.join("data/old").exists(), "replaced, not merged");
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(root).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o750, "the root takes the archive's own mode");
        assert!(root.join("data/empty").is_dir());
        assert_eq!(std::fs::read(root.join("..x")).unwrap(), b"dots");
        assert_eq!(std::fs::read(root.join("link")).unwrap(), b"new");
        assert_eq!(
            std::fs::read_link(root.join("dangling")).unwrap(),
            std::path::Path::new("missing")
        );
    }

    #[test]
    fn promote_into_an_empty_volume_keeps_and_refuses_a_newcomer() {
        let dir = staged(false);
        let root = dir.path();
        let out = sh(PROMOTE, &[root.to_str().unwrap(), "keep"]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            listing(root),
            ["-n", "..x", ".env", "dangling", "data", "link"]
        );

        // Something wrote there during the copy: keep mode moves nothing.
        let dir = staged(false);
        let root = dir.path();
        std::fs::write(root.join("surprise"), "theirs").unwrap();
        let out = sh(PROMOTE, &[root.to_str().unwrap(), "keep"]);
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        assert_eq!(std::fs::read(root.join("surprise")).unwrap(), b"theirs");
        assert!(root.join(STAGE).join("data/new").exists());
    }

    /// A source that holds a stage of its own (an interrupted copy INTO
    /// it) must not break the promotion: the sink drops it from the new
    /// stage, and only it — a nested directory of that name is the
    /// volume's data and arrives, and so does the archive's root entry.
    #[test]
    fn a_stage_the_source_carried_is_dropped_and_the_copy_still_promotes() {
        use std::io::Write;
        let src = tempfile::tempdir().unwrap();
        let from = src.path();
        std::fs::create_dir_all(from.join(STAGE).join("half")).unwrap();
        std::fs::write(from.join(STAGE).join("half/x"), "stale").unwrap();
        std::fs::create_dir_all(from.join("sub").join(STAGE)).unwrap();
        std::fs::write(from.join("sub").join(STAGE).join("keep"), "data").unwrap();
        std::fs::write(from.join("f"), "payload").unwrap();
        // The source helper's own tar words, with the local tar.
        let args = source_args("v", "busybox", "h");
        let tail = &args[args.iter().position(|a| a == "tar").unwrap()..];
        let tar = std::process::Command::new(&tail[0])
            .args(tail[1..].iter().map(|a| {
                if a == "/from" {
                    from.as_os_str().to_owned()
                } else {
                    a.into()
                }
            }))
            .output()
            .unwrap();
        assert!(tar.status.success(), "{tar:?}");
        // `PROMOTE` takes the root's owner and mode from the archive's
        // `./`, so it must still be in it (bsdtar, unlike the helper's
        // tar run as root, does not apply it to `.` on extraction).
        let archive = src.path().with_extension("tar");
        std::fs::write(&archive, &tar.stdout).unwrap();
        let names = std::process::Command::new("tar")
            .arg("-tf")
            .arg(&archive)
            .output()
            .unwrap();
        let _ = std::fs::remove_file(&archive);
        assert!(names.status.success(), "{names:?}");
        assert!(
            String::from_utf8(names.stdout)
                .unwrap()
                .lines()
                .any(|l| l == "./"),
            "the archive's root entry"
        );

        let dst = tempfile::tempdir().unwrap();
        let root = dst.path();
        let mut child = std::process::Command::new("sh")
            .args(["-c", SINK, "sh"])
            .arg(root)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&tar.stdout).unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(listing(&root.join(STAGE)), ["f", "sub"]);

        let out = sh(PROMOTE, &[root.to_str().unwrap(), "keep"]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(listing(root), ["f", "sub"]);
        assert_eq!(
            std::fs::read(root.join("sub").join(STAGE).join("keep")).unwrap(),
            b"data"
        );
    }

    /// Ctrl-C is watched from before the destination is created, so an
    /// interrupt right after the create still reaches `abandon`, which
    /// removes it — and only after the consent prompt, where Ctrl-C must
    /// still mean No. Read from the source: the window is one ssh call wide.
    #[test]
    fn ctrl_c_is_watched_from_before_the_create_and_after_the_prompt() {
        let src = include_str!("volume.rs");
        let start = src.find("pub fn run(").expect("run");
        let end = src[start..].find("\n}\n").expect("run's end") + start;
        let body = &src[start..end];
        let at = |needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("`{needle}` left run"))
        };
        let prompt = at("ui::confirm(");
        let watch = at("signal_hook::flag::register(");
        let create = at("create_args(");
        let undo = at("interrupted_create(");
        let stream = at("transfer(");
        assert!(prompt < watch, "Ctrl-C at the prompt must still mean No");
        assert!(
            watch < create,
            "an interrupt after the create must be caught"
        );
        assert!(create < undo && undo < stream);
        assert!(
            body[create..undo].contains("stop.load("),
            "a create that failed under Ctrl-C is undone"
        );
    }

    #[test]
    fn the_sink_lands_an_archive_in_a_fresh_stage() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join(STAGE)).unwrap();
        std::fs::write(root.join(STAGE).join("leftover"), "x").unwrap();
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("f"), "payload").unwrap();
        let tar = std::process::Command::new("tar")
            .args(["-cf", "-", "-C"])
            .arg(src.path())
            .arg(".")
            .output()
            .unwrap();
        assert!(tar.status.success());
        let mut child = std::process::Command::new("sh")
            .args(["-c", SINK, "sh"])
            .arg(root)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        child.stdin.take().unwrap().write_all(&tar.stdout).unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(listing(&root.join(STAGE)), ["f"]);
        assert_eq!(
            std::fs::read(root.join(STAGE).join("f")).unwrap(),
            b"payload"
        );
    }
}
