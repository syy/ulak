use std::fs::File;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use anyhow::{Context, Result};

use crate::catalog::{Bridge, Resolved};
use crate::docker::{Remote, Tty, status_code};
use crate::ssh::sh_quote;
use crate::ui::fail;

pub fn run(resolved: &Resolved, kind: Bridge) -> Result<ExitCode> {
    if help_wanted(resolved) {
        let remote = Remote::open()?;
        return status_code(remote.docker(&resolved.argv, None, Tty::Auto, &[])?);
    }
    match kind {
        Bridge::Pull => pull(resolved),
        Bridge::Push => push(resolved),
        Bridge::Confidential => confidential(resolved),
        Bridge::Cp => cp(resolved),
    }
}

// Only the carrier is stepped over, and only up to `--`, where pflag stops reading flags.
fn help_wanted(resolved: &Resolved) -> bool {
    let mut probe = resolved.argv.clone();
    let _ = take_flag(
        &mut probe,
        resolved.tail_start,
        carrier(resolved.entry.path),
        bool_shorthands(resolved.entry.path),
    );
    probe[resolved.tail_start..]
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--help" || a == "-h")
}

// `-` and the empty value both mean stdio to Docker: `-o ""` writes the archive to stdout.
fn named_file(carried: Option<String>) -> Option<String> {
    carried.filter(|p| p != "-" && !p.is_empty())
}

// An empty list means the file is a positional each handler locates itself.
fn carrier(path: &[&str]) -> &'static [&'static str] {
    match path.last().copied().unwrap_or_default() {
        "save" | "export" => &["-o", "--output"],
        "load" => &["-i", "--input"],
        _ => &[],
    }
}

// Keyed on the whole path: only `buildx history export` has `-D`.
fn bool_shorthands(path: &[&str]) -> &'static [&'static str] {
    match path {
        ["load"] | ["image", "load"] => &["-q"],
        ["buildx", "history", "export"] | ["builder", "history", "export"] => &["-D"],
        _ => &[],
    }
}

fn pull(resolved: &Resolved) -> Result<ExitCode> {
    let mut args = resolved.argv.clone();
    let flags = carrier(resolved.entry.path);
    let bools = bool_shorthands(resolved.entry.path);
    let out = take_flag(&mut args, resolved.tail_start, flags, bools)?;

    let remote = Remote::open()?;
    // Never a TTY: a pty would translate newlines and corrupt the tar stream.
    let (cmd, redacted) = remote.spell(&args, None, Tty::Never, &[]);
    let local = named_file(out).map(PathBuf::from);
    land(
        cmd,
        &redacted,
        local.as_deref(),
        OnTerminal::Refuse {
            command: &resolved.entry.name(),
        },
    )
}

pub enum OnTerminal<'a> {
    Refuse { command: &'a str },
    Print,
}

impl OnTerminal<'_> {
    fn refusal(&self, to_a_terminal: bool) -> Option<anyhow::Error> {
        match self {
            OnTerminal::Refuse { command } if to_a_terminal => Some(
                fail!("cowardly refusing to write `docker {command}` output to your terminal")
                    .now("name a file with -o, or redirect it: … > out")
                    .into_err(),
            ),
            _ => None,
        }
    }
}

pub fn land(
    mut cmd: std::process::Command,
    redacted: &str,
    local: Option<&Path>,
    on_terminal: OnTerminal<'_>,
) -> Result<ExitCode> {
    let Some(local) = local else {
        if let Some(refusal) = on_terminal.refusal(std::io::stdout().is_terminal()) {
            return Err(refusal);
        }
        cmd.stdout(Stdio::inherit());
        let status = cmd.status().context("cannot spawn ssh")?;
        crate::passthrough::record_ssh_audit(&cmd, redacted, status.code());
        return status_code(status);
    };

    // An empty path would stream into a bare `.ulak-partial` in the cwd; refuse first.
    if local.as_os_str().is_empty() {
        return Err(fail!("no file was named to write the output to")
            .now("give the flag a path: -o out.tar")
            .into_err());
    }
    if local.is_dir() {
        return Err(fail!("{} is a directory", local.display())
            .now("name the file to write, not the directory to write it in")
            .into_err());
    }
    let partial = local.with_file_name(format!(
        "{}{PARTIAL_SUFFIX}",
        local.file_name().unwrap_or_default().to_string_lossy()
    ));
    // `Drop` does not run on Ctrl-C, so leftovers are cleared by the next writer here.
    sweep(&holding(&partial), STALE);
    let file =
        File::create(&partial).with_context(|| format!("cannot write {}", partial.display()))?;
    cmd.stdout(Stdio::from(file));
    // The partial exists from here on; every error path must remove it.
    let status = match cmd.status() {
        Ok(status) => status,
        Err(e) => {
            let _ = std::fs::remove_file(&partial);
            return Err(anyhow::Error::new(e).context("cannot spawn ssh"));
        }
    };
    crate::passthrough::record_ssh_audit(&cmd, redacted, status.code());

    let placed = status
        .success()
        .then(|| {
            std::fs::rename(&partial, local)
                .with_context(|| format!("cannot put the output at {}", local.display()))
        })
        .transpose();
    if placed.is_err() || !status.success() {
        let _ = std::fs::remove_file(&partial);
    }
    placed?;
    status_code(status)
}

fn push(resolved: &Resolved) -> Result<ExitCode> {
    let mut args = resolved.argv.clone();
    let flags = carrier(resolved.entry.path);

    let source = if flags.is_empty() {
        import_source(&mut args, resolved.tail_start)
    } else {
        named_file(take_flag(
            &mut args,
            resolved.tail_start,
            flags,
            bool_shorthands(resolved.entry.path),
        )?)
    };

    let remote = Remote::open()?;
    let (mut cmd, redacted) = remote.spell(&args, None, Tty::Never, &[]);
    if let Some(path) = &source {
        let file = File::open(path).with_context(|| format!("cannot read {path}"))?;
        cmd.stdin(Stdio::from(file));
    }
    let status = cmd.status().context("cannot spawn ssh for docker")?;
    crate::passthrough::record_ssh_audit(&cmd, &redacted, status.code());
    status_code(status)
}

const IMPORT_VALUE_FLAGS: &[&str] = &["-c", "--change", "-m", "--message", "--platform"];

const CREATE_VALUE_FLAGS: &[&str] = &["-d", "--driver", "-l", "--label", "--template-driver"];

fn stream_instead(args: &mut [String], at: usize) -> Option<String> {
    (args[at] != "-").then(|| std::mem::replace(&mut args[at], "-".to_string()))
}

fn import_source(args: &mut [String], from: usize) -> Option<String> {
    let i = first_positional(args, from, IMPORT_VALUE_FLAGS)?;
    (!is_remote_source(&args[i]))
        .then(|| stream_instead(args, i))
        .flatten()
}

// One scan for both positionals: a second scan forgets that `--` already ended flag parsing.
fn create_source(args: &mut [String], from: usize) -> Option<String> {
    let file = *positionals(args, from, CREATE_VALUE_FLAGS).get(1)?;
    stream_instead(args, file)
}

fn confidential(resolved: &Resolved) -> Result<ExitCode> {
    let mut args = resolved.argv.clone();
    let source = create_source(&mut args, resolved.tail_start);

    let remote = Remote::open()?;
    let (mut cmd, redacted) = remote.spell(&args, None, Tty::Never, &[]);
    if let Some(path) = &source {
        let file = File::open(path).with_context(|| format!("cannot read {path}"))?;
        cmd.stdin(Stdio::from(file));
    } else if std::io::stdin().is_terminal() {
        return Err(fail!(
            "`docker {}` needs the secret's content",
            resolved.entry.name()
        )
        .now("name a local file, or pipe it in: … create NAME - < secret.txt")
        .into_err());
    }
    let status = cmd.status().context("cannot spawn ssh for docker")?;
    crate::passthrough::record_ssh_audit(&cmd, &redacted, status.code());
    status_code(status)
}

// Also HUP/INT/TERM: with no pty, a local Ctrl-C drops the connection instead of sending SIGINT.
const STAGE: &str = "set -e; mkdir -p \"$HOME/.ulak\"; \
                     S=$(mktemp -d \"$HOME/.ulak/cp.XXXXXX\"); \
                     trap 'rm -rf \"$S\"' EXIT HUP INT TERM; ";

fn quoted(opts: &[String]) -> String {
    opts.iter().fold(String::new(), |mut s, o| {
        s.push(' ');
        s.push_str(&sh_quote(o));
        s
    })
}

fn cp(resolved: &Resolved) -> Result<ExitCode> {
    let CpArgs {
        opts,
        follow,
        archive,
        src,
        dst,
    } = CpArgs::parse(resolved.tail())?;
    let (src, dst) = (src.as_str(), dst.as_str());
    let globals = &resolved.argv[..resolved.globals];

    let remote = Remote::open()?;
    // `-L` is applied locally going up; going down only the far side can see the container's link.
    let up_opts: Vec<String> = opts.iter().filter(|o| *o != "-L").cloned().collect();

    // Swept here because every copy direction takes this road.
    if let Some(local) = [src, dst]
        .into_iter()
        .find(|p| *p != "-" && split_container(p).is_none())
    {
        sweep(&holding(Path::new(local)), STALE);
    }

    match (split_container(src), split_container(dst)) {
        _ if src == "-" || dst == "-" => {
            let (mut cmd, redacted) = remote.spell(&resolved.argv, None, Tty::Never, &[]);
            let status = cmd.status().context("cannot spawn ssh for docker")?;
            crate::passthrough::record_ssh_audit(&cmd, &redacted, status.code());
            status_code(status)
        }
        (Some(_), Some(_)) | (None, None) => {
            let (mut cmd, redacted) = remote.spell(&resolved.argv, None, Tty::Never, &[]);
            let status = cmd.status().context("cannot spawn ssh for docker")?;
            crate::passthrough::record_ssh_audit(&cmd, &redacted, status.code());
            status_code(status)
        }
        (None, Some(_)) => cp_up(&remote, globals, src, dst, &up_opts, follow, archive),
        (Some(_), None) => cp_down(&remote, globals, src, dst, &opts),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CpFlag {
    Archive,
    Follow,
    Quiet,
}

fn cp_flag(name: &str) -> Option<CpFlag> {
    match name {
        "-a" | "--archive" => Some(CpFlag::Archive),
        "-L" | "--follow-link" => Some(CpFlag::Follow),
        "-q" | "--quiet" => Some(CpFlag::Quiet),
        _ => None,
    }
}

#[derive(Debug)]
struct CpArgs {
    // Canonical spellings only: `-a=false` turns `-a` off, so the typed word cannot be forwarded.
    opts: Vec<String>,
    follow: bool,
    archive: bool,
    src: String,
    dst: String,
}

impl CpArgs {
    fn parse(tail: &[String]) -> Result<CpArgs> {
        let (mut archive, mut follow, mut quiet) = (false, false, false);
        let mut paths = Vec::new();
        let mut only_paths = false;
        for arg in tail {
            if !only_paths && arg == "--" {
                only_paths = true;
                continue;
            }
            if only_paths || arg == "-" || !arg.starts_with('-') {
                paths.push(arg.clone());
                continue;
            }
            let mut set = |flag, on| match flag {
                CpFlag::Archive => archive = on,
                CpFlag::Follow => follow = on,
                CpFlag::Quiet => quiet = on,
            };
            if arg.starts_with("--") {
                let (name, value) = match arg.split_once('=') {
                    Some((name, value)) => (name, Some(value)),
                    None => (arg.as_str(), None),
                };
                let flag = cp_flag(name).ok_or_else(|| unknown_cp_flag(name))?;
                set(flag, cp_bool_value(name, value)?);
                continue;
            }
            // pflag bundles shorthands, and the last may take a value: `-aL=false`.
            let mut rest = &arg[1..];
            while let Some(c) = rest.chars().next() {
                rest = &rest[c.len_utf8()..];
                let short = format!("-{c}");
                let flag = cp_flag(&short).ok_or_else(|| unknown_cp_flag(&short))?;
                let value = rest.strip_prefix('=');
                if value.is_some() {
                    rest = "";
                }
                set(flag, cp_bool_value(&short, value)?);
            }
        }

        let [src, dst] = paths.as_slice() else {
            return Err(fail!("`docker cp` needs exactly two paths")
                .now("for example: ulak docker cp ./local.txt web:/app/local.txt")
                .now("or the other way: ulak docker cp web:/app/out.txt ./out.txt")
                .into_err());
        };
        // Docker refuses an empty path; here it would resolve to the whole project.
        for (path, end) in [(src, "source"), (dst, "destination")] {
            if path.is_empty() {
                return Err(fail!("the {end} of a copy cannot be empty")
                    .now("name both ends: ulak docker cp ./local.txt web:/app/local.txt")
                    .now("an empty word here would copy this whole directory")
                    .into_err());
            }
        }
        let mut opts = Vec::new();
        for (on, spelling) in [(archive, "-a"), (follow, "-L"), (quiet, "-q")] {
            if on {
                opts.push(spelling.to_string());
            }
        }
        Ok(CpArgs {
            opts,
            follow,
            archive,
            src: src.clone(),
            dst: dst.clone(),
        })
    }
}

// pflag parses bool values with `strconv.ParseBool`.
fn cp_bool_value(flag: &str, raw: Option<&str>) -> Result<bool> {
    match raw {
        None => Ok(true),
        Some("1" | "t" | "T" | "TRUE" | "true" | "True") => Ok(true),
        Some("0" | "f" | "F" | "FALSE" | "false" | "False") => Ok(false),
        Some(other) => Err(fail!("{flag} takes true or false, not `{other}`")
            .now(format!("write it as {flag} to turn it on, or leave it out"))
            .into_err()),
    }
}

fn unknown_cp_flag(flag: &str) -> anyhow::Error {
    fail!("`docker cp` has no flag {flag}")
        .now("it takes only -a/--archive, -L/--follow-link and -q/--quiet")
        .into_err()
}

fn split_contents_only(raw: &str) -> (&str, bool) {
    match raw.strip_suffix("/.") {
        Some(dir) if !dir.is_empty() => (dir, true),
        _ if raw == "." => (".", true),
        _ => (raw, false),
    }
}

// `-L` follows only the source's own symlink, unlike `tar -h`.
fn followed(local: &Path, src: &str) -> Result<(PathBuf, String)> {
    let target = std::fs::canonicalize(local).map_err(|_| {
        fail!("-L cannot follow {src}")
            .now("the link points at something that is not on this machine")
            .now("drop -L to copy the link itself")
            .into_err()
    })?;
    let dir = target
        .parent()
        .ok_or_else(|| fail!("cannot copy the filesystem root").into_err())?
        .to_path_buf();
    let name = target
        .file_name()
        .ok_or_else(|| fail!("cannot copy a path with no name: {src}").into_err())?
        .to_string_lossy()
        .into_owned();
    Ok((dir, name))
}

fn up_script(
    globals: &[String],
    opts: &[String],
    pack: &str,
    name: &str,
    dst: &str,
    archive: bool,
) -> String {
    // Untarring as the ssh user loses uid/gid, so `-a` streams into `docker cp -a -`,
    // which needs DEST to be a directory and cannot rename.
    if archive {
        return format!(
            "docker{globals} cp{opts} - {dst}",
            globals = quoted(globals),
            opts = quoted(opts),
            dst = sh_quote(dst)
        );
    }
    let staged = format!("\"$S\"/{}", sh_quote(name));
    let rename = if pack == name {
        String::new()
    } else {
        format!("mv \"$S\"/{} {staged}; ", sh_quote(pack))
    };
    // `-p`: otherwise the remote umask strips mode bits that `docker cp` preserves.
    format!(
        "{STAGE}tar -xpf - -C \"$S\"; {rename}docker{globals} cp{opts} {staged} {dst}",
        globals = quoted(globals),
        opts = quoted(opts),
        dst = sh_quote(dst),
    )
}

fn down_script(globals: &[String], opts: &[String], src: &str) -> String {
    format!(
        "{STAGE}docker{globals} cp{opts} {src} \"$S\"/; tar -C \"$S\" -cf - .",
        globals = quoted(globals),
        opts = quoted(opts),
        src = sh_quote(src),
    )
}

fn cp_up(
    remote: &Remote,
    globals: &[String],
    src: &str,
    dst: &str,
    opts: &[String],
    follow: bool,
    archive: bool,
) -> Result<ExitCode> {
    // Check the trailing `/.` before resolving: `PathBuf` drops it, and it means "contents".
    let (bare, contents_only) = split_contents_only(src);
    let local = absolute(Path::new(bare))?;
    // `symlink_metadata`: a dangling symlink is a valid `docker cp` source.
    if std::fs::symlink_metadata(&local).is_err() {
        return Err(fail!("{src} is not a file or directory on this machine")
            .now("check the path; `docker cp` reads its source locally")
            .into_err());
    }
    // The name comes from the path as typed, never from the link target.
    let (dir, name) = if contents_only {
        (local.clone(), ".".to_string())
    } else {
        let parent = local
            .parent()
            .ok_or_else(|| fail!("cannot copy the filesystem root").into_err())?;
        let name = local
            .file_name()
            .ok_or_else(|| fail!("cannot copy a path with no name: {src}").into_err())?
            .to_string_lossy()
            .into_owned();
        (parent.to_path_buf(), name)
    };

    let (pack_dir, pack_name) = if follow
        && !contents_only
        && std::fs::symlink_metadata(&local).is_ok_and(|m| m.is_symlink())
    {
        followed(&local, src)?
    } else {
        (dir, name.clone())
    };
    // `docker cp -a -` leaves no staging directory to rename a followed link in.
    if archive && pack_name != name {
        return Err(fail!("-a and -L together would land {pack_name}, not {name}")
            .now("-a carries ownership by streaming the archive as it is, and the name in it is the one the link points at")
            .now("name what the link points at yourself, or drop -a")
            .into_err());
    }
    let script = up_script(globals, opts, &pack_name, &name, dst, archive);

    // bsdtar archives com.apple.* xattrs by default; Linux daemons reject them with lsetxattr.
    let mut tar = Command::new("tar")
        .env("COPYFILE_DISABLE", "1")
        .arg("--no-xattrs")
        .arg("-C")
        .arg(&pack_dir)
        .args(["-cf", "-", "--"])
        .arg(&pack_name)
        .stdout(Stdio::piped())
        .spawn()
        .context("cannot run tar to pack the source (is tar installed?)")?;
    let packed = tar.stdout.take().expect("tar stdout was piped");

    let mut cmd = remote.script(&script, Tty::Never);
    cmd.stdin(Stdio::from(packed));
    let status = cmd.status().context("cannot spawn ssh for docker cp")?;
    crate::passthrough::record_ssh_audit(&cmd, &script, status.code());
    let packing = tar.wait().context("tar did not finish")?;
    if !packing.success() && status.success() {
        return Err(incomplete_send(src, dst));
    }
    status_code(status)
}

// tar exits non-zero for one unreadable member while still writing a valid archive of the rest.
fn incomplete_send(src: &str, dst: &str) -> anyhow::Error {
    fail!("could not read all of {src} to send it")
        .now("tar's own message is above")
        .now(format!(
            "the rest of it was copied — some of {dst} has changed, check before retrying"
        ))
        .into_err()
}

fn cp_down(
    remote: &Remote,
    globals: &[String],
    src: &str,
    dst: &str,
    opts: &[String],
) -> Result<ExitCode> {
    let dest = PathBuf::from(dst);
    // `/.` means contents, so several top-level entries are expected.
    let (_, contents_only) = split_contents_only(src);
    // Created before bytes move so tar merges into it; taken back if the copy fails.
    let fresh = contents_only && !dest.is_dir();
    if fresh {
        std::fs::create_dir_all(&dest)
            .with_context(|| format!("cannot create {}", dest.display()))?;
    }
    let into_dir = dest.is_dir();
    let parent = if into_dir {
        dest.clone()
    } else {
        holding(&dest)
    };
    if !parent.is_dir() {
        return Err(
            fail!("{} is not a directory on this machine", parent.display())
                .now("`docker cp` writes into an existing directory; create it first")
                .into_err(),
        );
    }

    let script = down_script(globals, opts, src);

    // Only a rename puts a whole tree in place without a half-replaced window.
    let stage = (!into_dir).then(|| Staging::beside(&parent)).transpose()?;
    let unpack_into = stage
        .as_ref()
        .map(|s| s.path.clone())
        .unwrap_or_else(|| parent.clone());

    let mut cmd = remote.script(&script, Tty::Never);
    cmd.stdout(Stdio::piped());
    let mut ssh = cmd.spawn().context("cannot spawn ssh for docker cp")?;
    let streamed = ssh.stdout.take().expect("ssh stdout was piped");

    let unpacked = unpack(&unpack_into, Stdio::from(streamed))?;
    let status = ssh.wait().context("ssh did not finish")?;
    crate::passthrough::record_ssh_audit(&cmd, &script, status.code());

    // `status()` is Ok for a tar that exited non-zero; both sides must succeed.
    let worked = status.success() && unpacked.success();
    if worked && let Some(stage) = &stage {
        place(&one_entry(&stage.path)?, &dest)?;
    }
    let given_back = !worked && fresh && give_back(&dest);
    if !unpacked.success() && status.success() {
        let mut err = fail!("the copy arrived but could not be unpacked here")
            .now("tar's own message is above");
        // Only the staged branch leaves the destination untouched.
        err = if stage.is_some() || given_back {
            err.now("nothing at the destination was changed")
        } else {
            err.now(format!(
                "some of it may already be in {} — check before retrying",
                dest.display()
            ))
        };
        return Err(err.into_err());
    }
    status_code(status)
}

// `remove_dir`, not `remove_dir_all`: whatever half-extracted must stay.
fn give_back(dest: &Path) -> bool {
    std::fs::remove_dir(dest).is_ok()
}

// `-p` keeps the sent modes, then the destination's own mode is restored:
// the archive root is the 0700 `mktemp -d` staging directory.
fn unpack(into: &Path, stream: Stdio) -> Result<std::process::ExitStatus> {
    let keep = std::fs::metadata(into).map(|m| m.permissions()).ok();
    let unpacked = Command::new("tar")
        .arg("-xpf")
        .arg("-")
        .arg("-C")
        .arg(into)
        .stdin(stream)
        .status()
        .context("cannot run tar to unpack the copy (is tar installed?)")?;
    if let Some(mode) = keep {
        let _ = std::fs::set_permissions(into, mode);
    }
    Ok(unpacked)
}

// Like Docker, never replace a non-directory with a directory. `exists` follows a dangling
// symlink, as Docker does.
fn place(staged: &Path, dest: &Path) -> Result<()> {
    if std::fs::symlink_metadata(staged).is_ok_and(|m| m.is_dir()) && dest.exists() {
        return Err(fail!("cannot copy a directory onto {}", dest.display())
            .now("`docker cp` refuses this too, and nothing here was changed")
            .now("name a directory to copy INTO, or remove the file first")
            .into_err());
    }
    if dest.is_file() || dest.is_symlink() {
        std::fs::remove_file(dest).with_context(|| format!("cannot replace {}", dest.display()))?;
    }
    std::fs::rename(staged, dest)
        .with_context(|| format!("cannot put {} at {}", staged.display(), dest.display()))
}

// Beside the destination so the rename stays on one filesystem; the clock avoids pid reuse.
struct Staging {
    path: PathBuf,
}

const STAGE_PREFIX: &str = ".ulak-cp-";

const PARTIAL_SUFFIX: &str = ".ulak-partial";

// Old enough that no live copy can still be using it.
const STALE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

impl Staging {
    fn beside(parent: &Path) -> Result<Staging> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let path = parent.join(format!("{STAGE_PREFIX}{}-{stamp:08x}", std::process::id()));
        std::fs::create_dir(&path).with_context(|| format!("cannot create {}", path.display()))?;
        Ok(Staging { path })
    }
}

fn sweep(parent: &Path, older_than: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(STAGE_PREFIX) && !name.ends_with(PARTIAL_SUFFIX) {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= older_than);
        if !stale {
            continue;
        }
        // Check the type rather than trust the name before `remove_dir_all`.
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            let _ = std::fs::remove_dir_all(entry.path());
        } else {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

// `Path::parent` is `Some("")` for a bare name.
fn holding(path: &Path) -> PathBuf {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf()
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn one_entry(stage: &Path) -> Result<PathBuf> {
    let mut found = Vec::new();
    for entry in
        std::fs::read_dir(stage).with_context(|| format!("cannot read {}", stage.display()))?
    {
        found.push(entry?.path());
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => Err(fail!("the copy arrived empty")
            .now("check that the path exists inside the container")
            .into_err()),
        n => Err(fail!("the copy arrived as {n} separate entries")
            .now("report this: `docker cp` produces exactly one")
            .into_err()),
    }
}

// Every pflag spelling; the last occurrence wins, and none may stay in argv for the server.
fn take_flag(
    args: &mut Vec<String>,
    from: usize,
    flags: &[&str],
    bools: &[&str],
) -> Result<Option<String>> {
    let mut last = None;
    // Each turn removes a carrier, so the loop terminates.
    while let Some(value) = take_one(args, from, flags, bools)? {
        last = Some(value);
    }
    Ok(last)
}

fn take_one(
    args: &mut Vec<String>,
    from: usize,
    flags: &[&str],
    bools: &[&str],
) -> Result<Option<String>> {
    if flags.is_empty() {
        return Ok(None);
    }
    let mut i = from;
    while i < args.len() {
        let arg = args[i].clone();
        // pflag stops reading flags at `--`.
        if arg == "--" {
            return Ok(None);
        }
        if let Some((flag, value)) = arg.split_once('=')
            && flags.contains(&flag)
        {
            args.remove(i);
            // pflag strips one `=` from a short flag's attached value only if more follows.
            let short = flag.len() == 2 && !flag.starts_with("--");
            return Ok(Some(if value.is_empty() && short {
                "=".to_string()
            } else {
                value.to_string()
            }));
        }
        if flags.contains(&arg.as_str()) {
            let value = args.get(i + 1).cloned().ok_or_else(|| needs_a_file(&arg))?;
            args.drain(i..=i + 1);
            return Ok(Some(value));
        }
        if arg.len() > 1
            && arg.starts_with('-')
            && !arg.starts_with("--")
            && let Some(value) = take_bundled(args, i, flags, bools)?
        {
            return Ok(Some(value));
        }
        i += 1;
    }
    Ok(None)
}

fn needs_a_file(flag: &str) -> anyhow::Error {
    fail!("{flag} needs a file path")
        .now(format!("for example: {flag} out.tar"))
        .into_err()
}

// pflag: the first value-taking letter of a bundle swallows the rest of the word.
fn take_bundled(
    args: &mut Vec<String>,
    at: usize,
    flags: &[&str],
    bools: &[&str],
) -> Result<Option<String>> {
    let word = args[at].clone();
    let mut kept = String::from("-");
    let mut rest = &word[1..];
    while !rest.is_empty() {
        let here = format!("-{rest}");
        if let Some(flag) = crate::passthrough::attached_short(&here, flags) {
            let tail = &here[flag.len()..];
            let value = tail.strip_prefix('=').unwrap_or(tail).to_string();
            if kept.len() > 1 {
                args[at] = kept;
            } else {
                args.remove(at);
            }
            return Ok(Some(value));
        }
        if flags.contains(&here.as_str()) {
            let value = args
                .get(at + 1)
                .cloned()
                .ok_or_else(|| needs_a_file(&here))?;
            args.remove(at + 1);
            if kept.len() > 1 {
                args[at] = kept;
            } else {
                args.remove(at);
            }
            return Ok(Some(value));
        }
        let c = rest.chars().next().expect("rest is not empty");
        rest = &rest[c.len_utf8()..];
        if bools.contains(&format!("-{c}").as_str()) {
            // A bool with `=` eats the rest of the word: `-q=truei` is invalid, not `-q -i`.
            if rest.starts_with('=') {
                return Ok(None);
            }
            kept.push(c);
            continue;
        }
        // An unknown shorthand whose remainder holds a carrier letter might hide a local path.
        return match flags.iter().find(|f| f.len() == 2 && rest.contains(&f[1..])) {
            Some(carrier) => Err(fail!("cannot tell what {word} means")
                .now(format!(
                    "it holds `{carrier}`, which names a file on THIS machine, behind a flag Ulak does not know"
                ))
                .now(format!("spell the file out on its own: {carrier} out.tar"))
                .into_err()),
            None => Ok(None),
        };
    }
    Ok(None)
}

fn positionals(args: &[String], from: usize, value_flags: &[&str]) -> Vec<usize> {
    let mut found = Vec::new();
    let mut i = from;
    let mut only_paths = false;
    while i < args.len() {
        let arg = &args[i];
        if !only_paths && arg == "--" {
            only_paths = true;
            i += 1;
            continue;
        }
        if only_paths || arg == "-" || !arg.starts_with('-') {
            found.push(i);
            i += 1;
            continue;
        }
        let flag = arg.split('=').next().unwrap_or(arg);
        if value_flags.contains(&flag) && !arg.contains('=') {
            i += 1;
        }
        i += 1;
    }
    found
}

fn first_positional(args: &[String], from: usize, value_flags: &[&str]) -> Option<usize> {
    positionals(args, from, value_flags).first().copied()
}

// Docker's `splitCpArg`: a leading `/` or `.` is local; otherwise a colon names a container.
fn split_container(arg: &str) -> Option<(String, String)> {
    if arg.starts_with('/') || arg.starts_with('.') {
        return None;
    }
    let (container, path) = arg.split_once(':')?;
    (!container.is_empty()).then(|| (container.to_string(), path.to_string()))
}

// `docker import` fetches only lowercase http:// and https://; anything else is a local file.
fn is_remote_source(raw: &str) -> bool {
    raw.starts_with("http://") || raw.starts_with("https://")
}

// Lexical, like Docker's client, so `nest/inner/..` still has a file name.
fn absolute(p: &Path) -> Result<PathBuf> {
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .context("cannot read current directory")?
            .join(p)
    };
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    const OUT: &[&str] = &["-o", "--output"];

    fn asks_for_help(args: &[&str]) -> bool {
        help_wanted(&crate::catalog::resolve(&v(args)).unwrap())
    }

    #[test]
    fn only_a_real_help_flag_is_forwarded_as_one() {
        for asking in [
            vec!["save", "--help"],
            vec!["save", "-h"],
            vec!["load", "--help"],
            vec!["export", "-h"],
            vec!["cp", "--help"],
            vec!["import", "--help"],
            vec!["save", "-o", "out.tar", "--help", "api"],
            vec!["save", "--help", "-o", "out.tar"],
            vec!["save", "--help", "-o"],
        ] {
            assert!(asks_for_help(&asking), "{asking:?} asks for help");
        }
        for filing in [
            vec!["save", "-o", "--help", "alpine:latest"],
            vec!["save", "-o", "-h", "alpine:latest"],
            vec!["save", "--output", "--help", "alpine:latest"],
            vec!["export", "-o", "--help", "api"],
            vec!["load", "-i", "--help"],
            vec!["load", "-qi", "--help"],
            vec!["buildx", "history", "export", "-o", "--help"],
            vec!["cp", "--", "--help", "ctr:/x"],
        ] {
            assert!(
                !asks_for_help(&filing),
                "{filing:?} names a file called --help, it does not ask for help"
            );
        }
    }

    #[test]
    fn the_output_flag_leaves_argv_in_all_three_spellings() {
        for spelling in [
            vec!["save", "-o", "api.tar", "api:latest"],
            vec!["save", "--output", "api.tar", "api:latest"],
            vec!["save", "--output=api.tar", "api:latest"],
        ] {
            let mut args = v(&spelling);
            let got = take_flag(&mut args, 1, OUT, &[]).unwrap();
            assert_eq!(got.as_deref(), Some("api.tar"), "{spelling:?}");
            assert_eq!(
                args,
                v(&["save", "api:latest"]),
                "the flag must not reach the server: {spelling:?}"
            );
        }
    }

    #[test]
    fn a_repeated_carrier_is_read_to_the_last_one_and_none_are_forwarded() {
        for (spelling, want) in [
            (
                vec!["save", "-o", "first.tar", "-o", "second.tar", "api"],
                "second.tar",
            ),
            (
                vec!["save", "-o", "first.tar", "--output=second.tar", "api"],
                "second.tar",
            ),
            (
                vec!["save", "-ofirst.tar", "-o", "second.tar", "api"],
                "second.tar",
            ),
            (
                vec!["save", "--output", "first.tar", "-osecond.tar", "api"],
                "second.tar",
            ),
            (
                vec!["save", "-o", "a.tar", "-o", "b.tar", "-o", "c.tar", "api"],
                "c.tar",
            ),
        ] {
            let mut args = v(&spelling);
            let got = take_flag(&mut args, 1, OUT, &[]).unwrap();
            assert_eq!(got.as_deref(), Some(want), "{spelling:?}");
            assert_eq!(
                args,
                v(&["save", "api"]),
                "a carrier survived into argv, so the server opens it: {spelling:?}"
            );
        }

        let mut args = v(&["load", "-qi", "first.tar", "-qi", "second.tar"]);
        let got = take_flag(&mut args, 1, &["-i", "--input"], &["-q"]).unwrap();
        assert_eq!(got.as_deref(), Some("second.tar"));
        assert_eq!(args, v(&["load", "-q", "-q"]));
    }

    #[test]
    fn the_attached_shorthand_is_read_and_not_forwarded() {
        for spelling in [
            vec!["save", "-oapi.tar", "api:latest"],
            vec!["save", "-o=api.tar", "api:latest"],
        ] {
            let mut args = v(&spelling);
            let got = take_flag(&mut args, 1, OUT, &[]).unwrap();
            assert_eq!(got.as_deref(), Some("api.tar"), "{spelling:?}");
            assert_eq!(args, v(&["save", "api:latest"]), "{spelling:?}");
        }
        let mut args = v(&["save", "-o==eq.tar", "api:latest"]);
        assert_eq!(
            take_flag(&mut args, 1, OUT, &[]).unwrap().as_deref(),
            Some("=eq.tar")
        );
    }

    #[test]
    fn a_bool_bundle_in_front_of_the_carrier_is_split_not_forwarded() {
        for spelling in [
            vec!["load", "-qi", "api.tar"],
            vec!["load", "-qiapi.tar"],
            vec!["load", "-qi=api.tar"],
        ] {
            let mut args = v(&spelling);
            let got = take_flag(&mut args, 1, &["-i", "--input"], &["-q"]).unwrap();
            assert_eq!(got.as_deref(), Some("api.tar"), "{spelling:?}");
            assert_eq!(args, v(&["load", "-q"]), "{spelling:?}");
        }
        let mut args = v(&["buildx", "history", "export", "-Doout.tar"]);
        assert_eq!(
            take_flag(&mut args, 3, OUT, &["-D"]).unwrap().as_deref(),
            Some("out.tar")
        );
        assert_eq!(args, v(&["buildx", "history", "export", "-D"]));
    }

    #[test]
    fn a_bundle_that_might_be_hiding_a_local_path_is_refused() {
        let mut args = v(&["save", "-xo", "out.tar", "api"]);
        let err = take_flag(&mut args, 1, OUT, &[]).unwrap_err();
        assert!(
            err.to_string().contains("cannot tell what -xo means"),
            "{err}"
        );

        let mut args = v(&["save", "-z", "api"]);
        assert!(take_flag(&mut args, 1, OUT, &[]).unwrap().is_none());
        assert_eq!(args, v(&["save", "-z", "api"]));
    }

    #[test]
    fn a_flag_without_its_file_is_reported_not_swallowed() {
        let mut args = v(&["save", "-o"]);
        let err = take_flag(&mut args, 1, OUT, &[]).unwrap_err();
        assert!(err.to_string().contains("needs a file path"), "{err}");
        let mut args = v(&["load", "-qi"]);
        let err = take_flag(&mut args, 1, &["-i", "--input"], &["-q"]).unwrap_err();
        assert!(err.to_string().contains("needs a file path"), "{err}");
    }

    #[test]
    fn no_output_flag_means_the_stream_stays_a_stream() {
        let mut args = v(&["save", "api:latest"]);
        assert!(take_flag(&mut args, 1, OUT, &[]).unwrap().is_none());
        assert_eq!(args, v(&["save", "api:latest"]));
        let mut args = v(&["save", "--", "-o", "api.tar"]);
        assert!(take_flag(&mut args, 1, OUT, &[]).unwrap().is_none());
        assert_eq!(args, v(&["save", "--", "-o", "api.tar"]));
    }

    #[test]
    fn a_flags_value_is_never_mistaken_for_the_positional() {
        let args = v(&["import", "-m", "imported", "x.tar", "repo:tag"]);
        assert_eq!(
            first_positional(&args, 1, IMPORT_VALUE_FLAGS).map(|i| args[i].as_str()),
            Some("x.tar")
        );
        let args = v(&["import", "--message=imported", "x.tar"]);
        assert_eq!(
            first_positional(&args, 1, IMPORT_VALUE_FLAGS).map(|i| args[i].as_str()),
            Some("x.tar")
        );
        let args = v(&["import", "-", "repo:tag"]);
        assert_eq!(first_positional(&args, 1, IMPORT_VALUE_FLAGS), Some(1));
    }

    #[test]
    fn a_positional_behind_the_terminator_is_still_found() {
        let args = v(&["import", "--", "-weird.tar", "repo:tag"]);
        assert_eq!(
            first_positional(&args, 1, IMPORT_VALUE_FLAGS).map(|i| args[i].as_str()),
            Some("-weird.tar")
        );
        let args = v(&["import", "--"]);
        assert_eq!(first_positional(&args, 1, IMPORT_VALUE_FLAGS), None);
    }

    #[test]
    fn secret_create_finds_the_file_after_the_name() {
        let mut args = v(&["secret", "create", "-l", "env=prod", "api-key", "key.txt"]);
        assert_eq!(create_source(&mut args, 2).as_deref(), Some("key.txt"));
        assert_eq!(
            args,
            v(&["secret", "create", "-l", "env=prod", "api-key", "-"]),
            "and the path does not reach the server"
        );
        let mut args = v(&["secret", "create", "-d", "vault", "api-key", "key.txt"]);
        assert_eq!(create_source(&mut args, 2).as_deref(), Some("key.txt"));
    }

    #[test]
    fn a_dash_leading_secret_file_behind_the_terminator_is_still_ours_to_read() {
        let mut args = v(&["secret", "create", "--", "key", "-secret.txt"]);
        assert_eq!(create_source(&mut args, 2).as_deref(), Some("-secret.txt"));
        assert_eq!(args, v(&["secret", "create", "--", "key", "-"]));
        let mut args = v(&["config", "create", "--", "name", "-f.txt"]);
        assert_eq!(create_source(&mut args, 2).as_deref(), Some("-f.txt"));
    }

    #[test]
    fn the_local_file_leaves_argv_as_a_dash() {
        let mut args = v(&["import", "./rootfs.tar", "repo:tag"]);
        assert_eq!(import_source(&mut args, 1).as_deref(), Some("./rootfs.tar"));
        assert_eq!(args, v(&["import", "-", "repo:tag"]));

        let mut args = v(&["secret", "create", "api-key", "secrets/api-key.txt"]);
        assert_eq!(
            create_source(&mut args, 2).as_deref(),
            Some("secrets/api-key.txt")
        );
        assert_eq!(args, v(&["secret", "create", "api-key", "-"]));

        let url = "https://example.invalid/rootfs.tar";
        let mut args = v(&["import", url, "repo:tag"]);
        assert!(import_source(&mut args, 1).is_none());
        assert_eq!(args, v(&["import", url, "repo:tag"]));

        let mut args = v(&["secret", "create", "api-key", "-"]);
        assert!(create_source(&mut args, 2).is_none());
        assert_eq!(args, v(&["secret", "create", "api-key", "-"]));
        let mut args = v(&["import", "-", "repo:tag"]);
        assert!(import_source(&mut args, 1).is_none());
        assert_eq!(args, v(&["import", "-", "repo:tag"]));

        let mut args = v(&["secret", "create", "api-key"]);
        assert!(create_source(&mut args, 2).is_none());
        assert_eq!(args, v(&["secret", "create", "api-key"]));
    }

    #[test]
    fn a_container_reference_is_told_from_a_local_path() {
        assert_eq!(
            split_container("web:/app"),
            Some(("web".into(), "/app".into()))
        );
        assert_eq!(
            split_container("a1b2c3:/etc/passwd"),
            Some(("a1b2c3".into(), "/etc/passwd".into()))
        );
        for local in ["./a:b.txt", "/tmp/a:b", "plain.txt"] {
            assert_eq!(split_container(local), None, "{local} is a local path");
        }
        assert_eq!(split_container(":/x"), None);
        assert_eq!(split_container("~/x:y"), Some(("~/x".into(), "y".into())));
    }

    #[test]
    fn a_trailing_colon_is_a_container_with_no_path() {
        assert_eq!(split_container("web:"), Some(("web".into(), String::new())));
    }

    #[test]
    fn a_url_import_is_the_servers_to_fetch() {
        assert!(is_remote_source("https://example.invalid/rootfs.tar"));
        assert!(is_remote_source("http://example.invalid/rootfs.tar"));
        assert!(!is_remote_source("./rootfs.tar"));
        for local in ["ftp://host/x.tar", "a://b", "HTTPS://host/x.tar"] {
            assert!(!is_remote_source(local), "{local} is a local file");
        }
    }

    #[test]
    fn cp_reads_its_flags_the_way_pflag_does() {
        let a = CpArgs::parse(&v(&["-aL", "f.txt", "web:/app/"])).unwrap();
        assert_eq!(a.opts, v(&["-a", "-L"]));
        assert!(a.follow && a.archive);
        assert_eq!((a.src.as_str(), a.dst.as_str()), ("f.txt", "web:/app/"));

        let a = CpArgs::parse(&v(&["--", "-weird.txt", "web:/app/"])).unwrap();
        assert!(a.opts.is_empty());
        assert_eq!(a.src, "-weird.txt");

        let a = CpArgs::parse(&v(&["-", "web:/app/"])).unwrap();
        assert_eq!(a.src, "-");

        let err = CpArgs::parse(&v(&["-az", "f", "web:/x"])).unwrap_err();
        assert!(err.to_string().contains("no flag -z"), "{err}");
    }

    #[test]
    fn cp_refuses_an_empty_path_the_way_docker_does() {
        for (spelling, end) in [
            (vec!["", "web:/backup"], "source"),
            (vec!["web:/app/out.txt", ""], "destination"),
            (vec!["-a", "", "web:/backup"], "source"),
        ] {
            let err = CpArgs::parse(&v(&spelling)).unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("the {end} of a copy cannot be empty")),
                "{spelling:?}: {err}"
            );
        }
        assert!(CpArgs::parse(&v(&["-", "web:/app/"])).is_ok());
        assert!(CpArgs::parse(&v(&[".", "web:/app/"])).is_ok());
    }

    #[test]
    fn cp_accepts_the_bool_spellings_pflag_accepts() {
        for (spelling, opts) in [
            (vec!["--quiet=true", "f", "web:/x"], vec!["-q"]),
            (vec!["-q=true", "f", "web:/x"], vec!["-q"]),
            (vec!["-q=1", "f", "web:/x"], vec!["-q"]),
            (vec!["-aL=true", "f", "web:/x"], vec!["-a", "-L"]),
        ] {
            let a = CpArgs::parse(&v(&spelling)).unwrap();
            assert_eq!(a.opts, v(&opts), "{spelling:?}");
            assert_eq!(a.archive, opts.contains(&"-a"), "{spelling:?}");
            assert_eq!(a.follow, opts.contains(&"-L"), "{spelling:?}");
            assert_eq!(
                (a.src.as_str(), a.dst.as_str()),
                ("f", "web:/x"),
                "and the flag is not read as a path: {spelling:?}"
            );
        }
        let a = CpArgs::parse(&v(&["-a=false", "f", "web:/x"])).unwrap();
        assert!(!a.archive, "-a=false turns -a off");
        assert!(a.opts.is_empty(), "and it must not travel: {:?}", a.opts);
        let a = CpArgs::parse(&v(&["--archive=false", "-L", "f", "web:/x"])).unwrap();
        assert_eq!(a.opts, v(&["-L"]));

        let err = CpArgs::parse(&v(&["-a=yes", "f", "web:/x"])).unwrap_err();
        assert!(err.to_string().contains("true or false"), "{err}");
    }

    #[test]
    fn only_a_trailing_slash_dot_means_the_contents() {
        assert_eq!(split_contents_only("./src/."), ("./src", true));
        assert_eq!(split_contents_only("/a/b/."), ("/a/b", true));
        assert_eq!(split_contents_only("."), (".", true));
        assert_eq!(split_contents_only("./data."), ("./data.", false));
        assert_eq!(split_contents_only("./dir/.."), ("./dir/..", false));
        assert_eq!(split_contents_only("./src"), ("./src", false));
    }

    #[test]
    fn cp_takes_only_the_three_flags_it_documents() {
        for (flag, means) in [
            ("-a", CpFlag::Archive),
            ("--archive", CpFlag::Archive),
            ("-L", CpFlag::Follow),
            ("--follow-link", CpFlag::Follow),
            ("-q", CpFlag::Quiet),
            ("--quiet", CpFlag::Quiet),
        ] {
            assert_eq!(cp_flag(flag), Some(means));
        }
        assert_eq!(cp_flag("-o"), None);
    }

    #[test]
    fn dockers_own_globals_reach_the_line_both_scripts_build() {
        let globals = v(&["--log-level", "debug"]);
        for archive in [false, true] {
            let up = up_script(
                &globals,
                &v(&["-q"]),
                "f.txt",
                "f.txt",
                "web:/app/",
                archive,
            );
            assert!(up.contains("docker --log-level debug cp -q"), "{up}");
        }
        let down = down_script(&globals, &v(&["-L"]), "web:/etc/hosts");
        assert!(down.contains("docker --log-level debug cp -L"), "{down}");
        let plain = up_script(&[], &[], "f.txt", "f.txt", "web:/app/", true);
        assert_eq!(plain, "docker cp - web:/app/");
    }

    #[test]
    fn a_source_that_could_not_be_read_whole_says_what_reached_the_container() {
        let err = crate::ui::flatten(&incomplete_send("./volumes/db", "ctr:/restore"));
        assert!(err.contains("could not read all of ./volumes/db"), "{err}");
        assert!(
            err.contains("ctr:/restore"),
            "the container destination has changed and must be named: {err}"
        );
    }

    #[test]
    fn the_untar_keeps_the_permission_bits_the_far_side_sent() {
        let up = up_script(&[], &[], "f.txt", "f.txt", "web:/app/", false);
        assert!(up.contains("tar -xpf -"), "{up}");
    }

    #[test]
    fn following_a_link_sends_its_target_under_the_links_own_name() {
        let script = up_script(&[], &[], "real", "link", "web:/d/", false);
        assert!(
            script.contains("mv \"$S\"/real \"$S\"/link; docker"),
            "{script}"
        );
        let script = up_script(&[], &[], "f.txt", "f.txt", "web:/d/", false);
        assert!(!script.contains("mv "), "{script}");
    }

    #[test]
    fn a_link_is_resolved_to_what_it_points_at_and_no_further() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir(root.join("real")).unwrap();
        std::fs::write(root.join("real/inner.txt"), b"INNER").unwrap();
        std::os::unix::fs::symlink("inner.txt", root.join("real/ilink")).unwrap();
        std::os::unix::fs::symlink("real", root.join("link")).unwrap();

        let (dir, name) = followed(&root.join("link"), "link").unwrap();
        assert_eq!(dir, root);
        assert_eq!(
            name, "real",
            "the tar is packed from what the link points at"
        );
        assert!(root.join("real/ilink").is_symlink());

        std::os::unix::fs::symlink("nowhere", root.join("broken")).unwrap();
        let err = followed(&root.join("broken"), "broken").unwrap_err();
        assert!(err.to_string().contains("-L cannot follow"), "{err}");
    }

    #[test]
    fn a_directory_is_never_put_where_a_file_already_is() {
        let tmp = tempfile::tempdir().unwrap();
        let staged = tmp.path().join("tree");
        std::fs::create_dir(&staged).unwrap();
        std::fs::write(staged.join("a.txt"), b"A").unwrap();

        let dest = tmp.path().join("target.txt");
        std::fs::write(&dest, b"PRECIOUS").unwrap();
        let err = place(&staged, &dest).unwrap_err();
        assert!(err.to_string().contains("cannot copy a directory"), "{err}");
        assert_eq!(std::fs::read(&dest).unwrap(), b"PRECIOUS");
        assert!(staged.is_dir(), "and the staged tree is untouched");

        let real = tmp.path().join("real.txt");
        std::fs::write(&real, b"REAL").unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(place(&staged, &link).is_err());
        assert_eq!(std::fs::read(&real).unwrap(), b"REAL");
    }

    #[test]
    fn a_file_still_replaces_what_is_there_and_a_tree_still_lands_on_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let staged = tmp.path().join("f.txt");
        std::fs::write(&staged, b"NEW").unwrap();
        let dest = tmp.path().join("old.txt");
        std::fs::write(&dest, b"OLD").unwrap();
        place(&staged, &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"NEW");

        let staged = tmp.path().join("tree");
        std::fs::create_dir(&staged).unwrap();
        let dest = tmp.path().join("fresh");
        place(&staged, &dest).unwrap();
        assert!(dest.join("").is_dir());
    }

    #[test]
    fn an_interrupted_copy_does_not_leave_its_staging_directory_forever() {
        let tmp = tempfile::tempdir().unwrap();
        let leaked = tmp.path().join(format!("{STAGE_PREFIX}1234-0000abcd"));
        std::fs::create_dir(&leaked).unwrap();
        std::fs::write(leaked.join("half"), b"x").unwrap();
        let partial = tmp.path().join(format!("api.tar{PARTIAL_SUFFIX}"));
        std::fs::write(&partial, b"half an image").unwrap();
        let mine = tmp.path().join("keep-me");
        std::fs::create_dir(&mine).unwrap();
        let finished = tmp.path().join("api.tar");
        std::fs::write(&finished, b"a whole image").unwrap();

        sweep(tmp.path(), STALE);
        assert!(
            leaked.is_dir(),
            "a fresh staging directory belongs to a live copy"
        );
        assert!(
            partial.is_file(),
            "and a fresh partial belongs to a live save"
        );

        sweep(tmp.path(), std::time::Duration::ZERO);
        assert!(!leaked.exists(), "a stale one is litter");
        assert!(!partial.exists(), "and so is a stale partial");
        assert!(mine.is_dir(), "and nothing else is touched");
        assert_eq!(std::fs::read(&finished).unwrap(), b"a whole image");
    }

    #[test]
    fn a_destination_a_failed_copy_created_is_given_back_unless_it_holds_something() {
        let tmp = tempfile::tempdir().unwrap();
        let fresh = tmp.path().join("fresh");
        std::fs::create_dir(&fresh).unwrap();
        assert!(
            give_back(&fresh),
            "a destination nothing landed in goes back"
        );
        assert!(!fresh.exists());

        let half = tmp.path().join("half");
        std::fs::create_dir(&half).unwrap();
        std::fs::write(half.join("landed.txt"), b"PART").unwrap();
        assert!(
            !give_back(&half),
            "and the caller is told, so it does not claim nothing was changed"
        );
        assert_eq!(std::fs::read(half.join("landed.txt")).unwrap(), b"PART");
    }

    #[test]
    fn the_copy_keeps_the_destinations_own_mode_and_the_modes_below_it() {
        use std::os::unix::fs::PermissionsExt;
        let mode_of = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let chmod = |p: &Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
        };

        let tmp = tempfile::tempdir().unwrap();
        let stage = tmp.path().join("stage");
        std::fs::create_dir(&stage).unwrap();
        let inner = stage.join("tree");
        std::fs::create_dir(&inner).unwrap();
        std::fs::write(inner.join("f.txt"), b"F").unwrap();
        chmod(&inner.join("f.txt"), 0o666);
        chmod(&inner, 0o777);
        chmod(&stage, 0o700);
        let archive = tmp.path().join("copy.tar");
        assert!(
            Command::new("tar")
                .arg("-C")
                .arg(&stage)
                .arg("-cf")
                .arg(&archive)
                .arg(".")
                .status()
                .unwrap()
                .success()
        );

        let dest = tmp.path().join("landing");
        std::fs::create_dir(&dest).unwrap();
        chmod(&dest, 0o755);
        let file = File::open(&archive).unwrap();
        assert!(unpack(&dest, Stdio::from(file)).unwrap().success());

        assert_eq!(
            mode_of(&dest),
            0o755,
            "the destination keeps its own mode, not the staging directory's"
        );
        assert_eq!(
            mode_of(&dest.join("tree")),
            0o777,
            "everything BELOW it keeps what the far side sent"
        );
        assert_eq!(mode_of(&dest.join("tree/f.txt")), 0o666);
    }

    #[test]
    fn a_binary_stream_is_refused_a_terminal_and_text_is_not() {
        let refuse = OnTerminal::Refuse { command: "save" };
        let err = refuse.refusal(true).expect("a terminal is refused");
        assert!(err.to_string().contains("cowardly refusing"), "{err}");
        assert!(
            err.to_string().contains("docker save"),
            "and it names the command that was typed: {err}"
        );
        assert!(
            refuse.refusal(false).is_none(),
            "a pipe is what `… > out.tar` and `… | docker load` are"
        );
        assert!(OnTerminal::Print.refusal(true).is_none());
    }

    #[test]
    fn an_empty_carrier_value_names_no_file_the_way_docker_reads_one() {
        for spelling in [
            vec!["save", "-o", "", "api"],
            vec!["save", "--output=", "api"],
        ] {
            let mut args = v(&spelling);
            let got = take_flag(&mut args, 1, OUT, &[]).unwrap();
            assert_eq!(got.as_deref(), Some(""), "{spelling:?}");
            assert_eq!(args, v(&["save", "api"]), "{spelling:?}");
            assert_eq!(named_file(got), None, "no file was named: {spelling:?}");
        }
        let mut args = v(&["save", "-o=", "api"]);
        let got = take_flag(&mut args, 1, OUT, &[]).unwrap();
        assert_eq!(got.as_deref(), Some("="));
        assert_eq!(named_file(got).as_deref(), Some("="));
        assert_eq!(args, v(&["save", "api"]));
        assert_eq!(named_file(Some("-".into())), None);
        assert_eq!(
            named_file(Some("api.tar".into())).as_deref(),
            Some("api.tar")
        );

        let cmd = Command::new("/there-is-no-such-binary");
        let err = land(cmd, "redacted", Some(Path::new("")), OnTerminal::Print).unwrap_err();
        assert!(err.to_string().contains("no file was named"), "{err}");
        assert!(
            !Path::new(PARTIAL_SUFFIX).exists(),
            "and nothing was opened to hold the transfer"
        );
    }

    #[test]
    fn a_partial_that_could_not_be_written_does_not_outlive_the_command() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("api.tar");
        let cmd = Command::new(tmp.path().join("there-is-no-such-binary"));
        let err = land(cmd, "redacted", Some(&out), OnTerminal::Print).unwrap_err();
        assert!(err.to_string().contains("cannot spawn ssh"), "{err}");
        assert!(!out.with_file_name("api.tar.ulak-partial").exists());
        assert!(!out.exists(), "and the output itself was never created");
    }
}
