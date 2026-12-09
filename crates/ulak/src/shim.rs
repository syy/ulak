//! The stand-in `docker` that lets a project's own scripts reach the server unedited.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Result;

use crate::ssh::sh_quote;
use crate::ui::{self, fail};

const SPELLINGS: &[(&str, &str)] = &[("docker", ""), ("docker-compose", "compose")];

const BEGIN: &str = "# >>> ulak shim >>>";
const END: &str = "# <<< ulak shim <<<";

pub fn install() -> Result<ExitCode> {
    let dir = write_stand_ins()?;
    ui::ok(&format!(
        "wrote {} stand-in(s): {}",
        SPELLINGS.len(),
        dir.display()
    ));

    let Some(shell) = Shell::detect() else {
        ui::warn("this shell is not one Ulak knows how to edit, so it did not touch anything");
        ui::dim("put this on your PATH by hand, in whatever your shell reads at startup:");
        ui::dim(&format!("    {}", Shell::Posix.export_line(&dir)?));
        return Ok(ExitCode::SUCCESS);
    };

    let rc = shell.rc(&crate::config::home_dir()?);
    let line = shell.export_line(&dir)?;
    let existing = read_or_empty(&rc)?;

    if checked_profile(&rc, block_of(&existing))? == Some(line.trim()) {
        ui::ok(&format!("already on your PATH, from {}", rc.display()));
        return Ok(ExitCode::SUCCESS);
    }

    ui::info(&format!("{} would gain:", rc.display()));
    for l in block(&line).lines() {
        ui::dim(&format!("    {l}"));
    }
    if !ui::confirm(&format!("add it to {}?", rc.display()))? {
        ui::info("left your shell alone — add this line yourself when you want it:");
        ui::dim(&format!("    {line}"));
        return Ok(ExitCode::SUCCESS);
    }

    let updated = checked_profile(&rc, with_block(&existing, &line))?;
    write_preserving(&rc, &updated)?;
    ui::ok(&format!("added the block to {}", rc.display()));
    if let Some(reload) = shell.reload(&rc) {
        ui::dim("open a new shell, or load it here:");
        ui::dim(&format!("    {reload}"));
    } else {
        ui::dim("open a new shell to use it");
    }
    ui::dim("take it back at any time: ulak shim uninstall");
    Ok(ExitCode::SUCCESS)
}

pub fn uninstall() -> Result<ExitCode> {
    let dir = shim_dir()?;
    // The profile goes first: removing the executable and then failing to rewrite the profile
    // would leave a dead `docker` in every new shell.
    if let Some(shell) = Shell::detect() {
        let rc = shell.rc(&crate::config::home_dir()?);
        let existing = read_or_empty(&rc)?;
        if checked_profile(&rc, block_of(&existing))?.is_some() {
            let updated = checked_profile(&rc, without_block(&existing))?;
            write_preserving(&rc, &updated)?;
            ui::ok(&format!("removed the block from {}", rc.display()));
            ui::dim("this shell still has the old PATH — open a new one");
        } else {
            ui::info(&format!("{} had no Ulak block", rc.display()));
        }
    } else {
        ui::dim("if you added a PATH line by hand, remove it yourself");
    }

    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|e| {
            fail!("cannot remove {}: {e}", dir.display())
                .now("remove it by hand, then rerun: ulak shim uninstall")
                .into_err()
        })?;
        ui::ok(&format!("removed {}", dir.display()));
    } else {
        ui::info("there were no stand-ins to remove");
    }
    Ok(ExitCode::SUCCESS)
}

pub fn status() -> Result<ExitCode> {
    let dir = shim_dir()?;
    let s = ui::style_stdout();
    println!("{}ulak shim{}", s.bold, s.off);

    let written: Vec<&str> = SPELLINGS
        .iter()
        .map(|(n, _)| *n)
        .filter(|n| dir.join(n).exists())
        .collect();
    if written.is_empty() {
        println!("  no stand-ins written — install them: ulak shim install");
    } else {
        println!("  written    {} ({})", dir.display(), written.join(", "));
    }

    let stale = std::fs::read_to_string(dir.join("docker"))
        .ok()
        .and_then(|body| target_of(&body))
        .filter(|target| !Path::new(target).exists());
    if let Some(gone) = stale {
        ui::warn(&format!(
            "the stand-ins call {gone}, which is not there any more — every `docker` in a script will say \"not found\""
        ));
        ui::dim("point them at this ulak: ulak shim install");
    }

    let path = std::env::var_os("PATH").unwrap_or_default();
    let on_path = path_entries(&path).any(|p| p == dir);
    println!(
        "  on PATH    {}",
        if on_path { "yes" } else { "no (this shell)" }
    );

    match first_on_path("docker", &path) {
        Some(found) if found.starts_with(&dir) => {
            println!(
                "  docker     {} {}→{} the server",
                found.display(),
                s.dim,
                s.off
            );
        }
        Some(found) => println!("  docker     {}", found.display()),
        None => println!("  docker     nothing named docker is on this PATH"),
    }
    Ok(ExitCode::SUCCESS)
}

pub fn run(argv: Vec<OsString>) -> Result<ExitCode> {
    let Some((program, rest)) = argv.split_first() else {
        return Err(fail!("there is no command to run")
            .now("name one after `--`, e.g. ulak shim run -- ./scripts/start.sh")
            .into_err());
    };
    let dir = write_stand_ins()?;
    let inherited = std::env::var_os("PATH").filter(|p| !p.is_empty());
    let path = path_with_shim(&dir, inherited.as_deref()).map_err(|e| {
        fail!("cannot put {} on PATH: {e}", dir.display())
            .now("set XDG_STATE_HOME to a path without ':' and retry")
            .into_err()
    })?;
    ui::dim("docker in this command goes to the server");
    let status = std::process::Command::new(program)
        .args(rest)
        .env("PATH", &path)
        .status()
        .map_err(|e| {
            fail!("cannot run {}: {e}", Path::new(program).display())
                .now("check that it exists and is executable from this directory")
                .into_err()
        })?;
    crate::docker::status_code(status)
}

fn shim_dir() -> Result<PathBuf> {
    Ok(crate::invocation::state_dir_required()?.join("shim"))
}

fn write_stand_ins() -> Result<PathBuf> {
    let me = std::env::current_exe().map_err(|e| {
        fail!("cannot locate this ulak binary, so the stand-in has nothing to call: {e}")
            .now("run ulak by its installed path rather than through a shell function or alias")
            .into_err()
    })?;
    let ulak = me.to_str().ok_or_else(|| {
        fail!("this ulak binary's path is not valid UTF-8, so no stand-in can call it")
            .now("install ulak somewhere its path is plain text")
            .into_err()
    })?;

    let dir = shim_dir()?;
    crate::invocation::private_dir(&dir).map_err(|e| {
        fail!("cannot create {}: {e}", dir.display())
            .now("check that the state directory is writable")
            .into_err()
    })?;
    for (name, subcommand) in SPELLINGS {
        write_runnable(&dir.join(name), &script(ulak, subcommand))?;
    }
    Ok(dir)
}

// The directory is already 0700, so widening the file does not widen who can reach it.
fn write_runnable(path: &Path, body: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    crate::invocation::write_private(path, body.as_bytes())
        .and_then(|()| std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)))
        .map_err(|e| {
            fail!("cannot write {}: {e}", path.display())
                .now("check that the state directory is writable")
                .into_err()
        })
}

fn script(ulak: &str, subcommand: &str) -> String {
    let mut call = format!("exec {} docker", sh_quote(ulak));
    if !subcommand.is_empty() {
        call.push(' ');
        call.push_str(subcommand);
    }
    format!(
        "#!/bin/sh\n\
         # Written by `ulak shim install`. Remove it with `ulak shim uninstall`.\n\
         {call} \"$@\"\n"
    )
}

// Undoes exactly what `sh_quote` does, for lines `script` wrote; not a shell parser.
fn target_of(body: &str) -> Option<String> {
    let rest = body.lines().find_map(|l| l.strip_prefix("exec "))?;
    let Some(quoted) = rest.strip_prefix('\'') else {
        return Some(rest.split(' ').next()?.to_string());
    };
    let mut out = String::new();
    let mut chars = quoted.chars();
    while let Some(c) = chars.next() {
        if c != '\'' {
            out.push(c);
            continue;
        }
        let mut probe = chars.clone();
        if probe.next() == Some('\\') && probe.next() == Some('\'') && probe.next() == Some('\'') {
            out.push('\'');
            chars = probe;
            continue;
        }
        return Some(out);
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shell {
    Zsh,
    Bash,
    Fish,
    Posix,
}

impl Shell {
    fn detect() -> Option<Shell> {
        let shell = std::env::var_os("SHELL")?;
        Shell::from_name(Path::new(&shell).file_name()?.to_str()?)
    }

    fn from_name(name: &str) -> Option<Shell> {
        match name {
            "zsh" => Some(Shell::Zsh),
            "bash" => Some(Shell::Bash),
            "fish" => Some(Shell::Fish),
            _ => None,
        }
    }

    fn rc(&self, home: &Path) -> PathBuf {
        match self {
            Shell::Zsh => home.join(".zshrc"),
            Shell::Bash => home.join(".bashrc"),
            Shell::Fish => home.join(".config/fish/config.fish"),
            Shell::Posix => home.join(".profile"),
        }
    }

    // `:` is refused because Unix PATH has no escape for its separator.
    fn export_line(&self, dir: &Path) -> Result<String> {
        let raw = profile_path_entry(dir)?;
        Ok(match self {
            Shell::Fish => format!("set -gx PATH {} $PATH", fish_quote(raw)),
            _ => format!("export PATH={}:\"$PATH\"", sh_quote(raw)),
        })
    }

    fn reload(&self, rc: &Path) -> Option<String> {
        let raw = rc.to_str()?;
        if raw.contains(['\n', '\r']) {
            return None;
        }
        Some(match self {
            Shell::Fish => format!("source {}", fish_quote(raw)),
            _ => format!(". {}", sh_quote(raw)),
        })
    }
}

fn profile_path_entry(path: &Path) -> Result<&str> {
    let raw = path.to_str().ok_or_else(|| {
        fail!(
            "{} is not valid UTF-8, so it cannot be written into a shell profile",
            path.display()
        )
        .now("set XDG_STATE_HOME to a plain-text path and retry")
        .into_err()
    })?;
    if raw.contains([':', '\n', '\r']) {
        return Err(fail!(
            "{} cannot be one PATH entry because its name contains ':' or a newline",
            path.display()
        )
        .now("set XDG_STATE_HOME to a path without ':' or newlines and retry")
        .into_err());
    }
    Ok(raw)
}

// Fish single quotes keep everything but `'` and `\`, which are escaped inside them.
fn fish_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn block(line: &str) -> String {
    format!("{BEGIN}\n{line}\n{END}\n")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BlockSpan {
    start: usize,
    body_start: usize,
    body_end: usize,
    end: usize,
}

// A missing end fence is not "the block runs to EOF": the rest of the profile is the user's.
fn block_span(existing: &str) -> std::result::Result<Option<BlockSpan>, &'static str> {
    let mut offset = 0;
    let mut open: Option<(usize, usize)> = None;
    let mut found = None;
    for line in existing.split_inclusive('\n') {
        let start = offset;
        let end = start + line.len();
        offset = end;
        match line.trim() {
            BEGIN => {
                if open.is_some() {
                    return Err("an opening fence appears before the previous block ends");
                }
                if found.is_some() {
                    return Err("more than one Ulak shim block is present");
                }
                open = Some((start, end));
            }
            END => {
                let Some((block_start, body_start)) = open.take() else {
                    return Err("an ending fence appears without an opening fence");
                };
                found = Some(BlockSpan {
                    start: block_start,
                    body_start,
                    body_end: start,
                    end,
                });
            }
            _ => {}
        }
    }
    if open.is_some() {
        return Err("an opening fence has no ending fence");
    }
    Ok(found)
}

fn block_of(existing: &str) -> std::result::Result<Option<&str>, &'static str> {
    Ok(block_span(existing)?.map(|span| existing[span.body_start..span.body_end].trim()))
}

fn with_block(existing: &str, line: &str) -> std::result::Result<String, &'static str> {
    let fresh = block(line);
    if let Some(span) = block_span(existing)? {
        let mut out = String::with_capacity(existing.len() - (span.end - span.start) + fresh.len());
        out.push_str(&existing[..span.start]);
        out.push_str(&fresh);
        out.push_str(&existing[span.end..]);
        return Ok(out);
    }
    let mut out = existing.to_string();
    if !out.is_empty() {
        // One added newline, so `without_block` can restore whether the file ended in one.
        out.push('\n');
    }
    out.push_str(&fresh);
    Ok(out)
}

fn without_block(existing: &str) -> std::result::Result<String, &'static str> {
    let Some(span) = block_span(existing)? else {
        return Ok(existing.to_string());
    };
    let mut start = span.start;
    let before = &existing[..start];
    // Take back exactly the separator `with_block` added, never the user's blank lines.
    if before.ends_with("\r\n\r\n") {
        start -= 2;
    } else if before.ends_with('\n') {
        start -= 1;
    }
    let mut out = String::with_capacity(existing.len() - (span.end - start));
    out.push_str(&existing[..start]);
    out.push_str(&existing[span.end..]);
    Ok(out)
}

fn checked_profile<T>(path: &Path, result: std::result::Result<T, &str>) -> Result<T> {
    result.map_err(|why| {
        fail!(
            "{} has a malformed Ulak shim block: {why}",
            path.display()
        )
        .now(format!(
            "leave every other line intact; keep one complete {BEGIN:?} through {END:?} block, or remove the stray fence, then retry"
        ))
        .into_err()
    })
}

fn read_or_empty(path: &Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // NotFound also means a dangling symlink; replacing it would silently destroy the link.
            match std::fs::symlink_metadata(path) {
                Err(meta) if meta.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
                Ok(meta) if meta.file_type().is_symlink() => Err(fail!(
                    "cannot read {}: its symlink target is missing",
                    path.display()
                )
                .now("restore the target, or remove the dangling symlink, then rerun")
                .into_err()),
                _ => Err(fail!("cannot read {}: {e}", path.display())
                    .now("check that you can read it, then rerun")
                    .into_err()),
            }
        }
        Err(e) => Err(fail!("cannot read {}: {e}", path.display())
            .now("check that you can read it, then rerun")
            .into_err()),
    }
}

fn write_preserving(path: &Path, contents: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    // Renaming over a symlink replaces the link (dotfile managers), so follow it first.
    let target = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => std::fs::canonicalize(path).map_err(|e| {
            fail!(
                "cannot follow {} to the profile it names: {e}",
                path.display()
            )
            .now("restore its symlink target, then rerun")
            .into_err()
        })?,
        Ok(_) => path.to_path_buf(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => path.to_path_buf(),
        Err(e) => {
            return Err(fail!("cannot inspect {}: {e}", path.display())
                .now("check that you can read and write it, then rerun")
                .into_err());
        }
    };
    let mode = std::fs::metadata(&target)
        .map(|m| m.permissions().mode() & 0o7777)
        .ok()
        .unwrap_or(0o644);
    let tmp = target.with_extension(format!("ulak-tmp.{}", std::process::id()));
    let mut created = false;
    let result = (|| -> std::io::Result<()> {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Final mode at create time: create-then-chmod leaves a wider file visible meanwhile.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        created = true;
        // `create_new` refuses a stale temp or a symlink at this predictable name.
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        file.write_all(contents.as_bytes())?;
        std::fs::rename(&tmp, &target)
    })();
    result.map_err(|e| {
        if created {
            let _ = std::fs::remove_file(&tmp);
        }
        fail!("cannot write {}: {e}", path.display())
            .now(format!(
                "check that you can write it; if no other shim command is running, remove {} and retry",
                tmp.display()
            ))
            .into_err()
    })
}

fn path_entries(path: &OsStr) -> impl Iterator<Item = PathBuf> + '_ {
    std::env::split_paths(path)
}

fn path_with_shim(
    dir: &Path,
    inherited: Option<&OsStr>,
) -> std::result::Result<OsString, std::env::JoinPathsError> {
    let mut entries = vec![dir.to_path_buf()];
    if let Some(path) = inherited {
        entries.extend(path_entries(path));
    }
    std::env::join_paths(entries)
}

fn first_on_path(name: &str, path: &OsStr) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    path_entries(path).find_map(|dir| {
        let candidate = dir.join(name);
        let runnable = std::fs::metadata(&candidate)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
        runnable.then_some(candidate)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stand_in_calls_ulak_rather_than_the_next_docker_on_the_path() {
        let body = script("/opt/ulak", "");
        assert!(body.contains("exec /opt/ulak docker \"$@\""), "{body}");
        assert!(!body.contains("exec docker"), "{body}");
    }

    #[test]
    fn the_hyphenated_spelling_becomes_the_compose_subcommand() {
        let body = script("/opt/ulak", "compose");
        assert!(
            body.contains("exec /opt/ulak docker compose \"$@\""),
            "{body}"
        );
    }

    #[test]
    fn a_binary_path_with_a_space_survives_the_shell() {
        let body = script("/Applications/My Tools/ulak", "");
        assert!(
            body.contains("exec '/Applications/My Tools/ulak' docker"),
            "{body}"
        );
    }

    #[test]
    fn the_binary_a_stand_in_calls_can_be_read_back_out_of_it() {
        for path in [
            "/opt/ulak",
            "/Applications/My Tools/ulak",
            "/home/o'brien/bin/ulak",
        ] {
            assert_eq!(
                target_of(&script(path, "")).as_deref(),
                Some(path),
                "did not survive the round trip"
            );
            assert_eq!(target_of(&script(path, "compose")).as_deref(), Some(path));
        }
        assert_eq!(target_of("#!/bin/sh\n"), None);
    }

    #[test]
    fn both_docker_spellings_get_a_stand_in() {
        let names: Vec<&str> = SPELLINGS.iter().map(|(n, _)| *n).collect();
        assert_eq!(names, vec!["docker", "docker-compose"]);
    }

    #[test]
    fn each_shell_gets_the_syntax_it_can_actually_read() {
        let dir = Path::new("/state/ulak/shim");
        assert_eq!(
            Shell::Zsh.export_line(dir).unwrap(),
            "export PATH=/state/ulak/shim:\"$PATH\""
        );
        assert_eq!(
            Shell::Bash.export_line(dir).unwrap(),
            "export PATH=/state/ulak/shim:\"$PATH\""
        );
        assert_eq!(
            Shell::Fish.export_line(dir).unwrap(),
            "set -gx PATH '/state/ulak/shim' $PATH"
        );
        assert_eq!(
            Shell::Fish.rc(Path::new("/home/a")).to_string_lossy(),
            "/home/a/.config/fish/config.fish"
        );
    }

    #[test]
    fn a_path_in_a_profile_is_quoted_for_that_shell_and_never_split_on_a_colon() {
        let odd = Path::new("/state/My Tools/$prod/o'brien\\bin");
        assert_eq!(
            Shell::Zsh.export_line(odd).unwrap(),
            "export PATH='/state/My Tools/$prod/o'\\''brien\\bin':\"$PATH\""
        );
        assert_eq!(
            Shell::Fish.export_line(odd).unwrap(),
            "set -gx PATH '/state/My Tools/$prod/o\\'brien\\\\bin' $PATH"
        );
        assert!(Shell::Zsh.export_line(Path::new("/state/a:b")).is_err());
    }

    #[test]
    fn an_unknown_shell_is_not_guessed() {
        assert_eq!(Shell::from_name("zsh"), Some(Shell::Zsh));
        assert_eq!(Shell::from_name("nu"), None);
        assert_eq!(Shell::from_name("tcsh"), None);
    }

    #[test]
    fn installing_twice_replaces_the_block_rather_than_adding_one() {
        let rc = "export EDITOR=vim\n";
        let once = with_block(rc, "export PATH=\"/a:$PATH\"").unwrap();
        let twice = with_block(&once, "export PATH=\"/b:$PATH\"").unwrap();
        assert_eq!(twice.matches(BEGIN).count(), 1, "{twice}");
        assert!(twice.contains("/b"), "{twice}");
        assert!(!twice.contains("/a"), "{twice}");
        assert!(twice.contains("export EDITOR=vim"), "{twice}");
    }

    #[test]
    fn uninstall_removes_the_block_and_leaves_every_other_line_alone() {
        let rc = "export EDITOR=vim\nalias ll='ls -la'\n";
        let installed = with_block(rc, "export PATH=\"/a:$PATH\"").unwrap();
        assert_eq!(without_block(&installed).unwrap(), rc);

        let no_final_newline = "export EDITOR=vim";
        let installed = with_block(no_final_newline, "export PATH=\"/a:$PATH\"").unwrap();
        assert_eq!(
            without_block(&installed).unwrap(),
            no_final_newline,
            "uninstall must restore whether the user's last line had a newline"
        );
    }

    #[test]
    fn a_profile_that_held_only_the_block_comes_back_empty() {
        let installed = with_block("", "export PATH=\"/a:$PATH\"").unwrap();
        assert_eq!(without_block(&installed).unwrap(), "");
    }

    #[test]
    fn the_line_already_in_place_is_recognised() {
        let line = "export PATH=\"/a:$PATH\"";
        let rc = with_block("export EDITOR=vim\n", line).unwrap();
        assert_eq!(block_of(&rc).unwrap(), Some(line));
        assert_eq!(block_of("export EDITOR=vim\n").unwrap(), None);
    }

    #[test]
    fn an_incomplete_or_duplicated_block_is_refused_without_rewriting_a_profile() {
        let broken = [
            format!("before\n{BEGIN}\nafter\n"),
            format!("before\n{END}\nafter\n"),
            format!("{BEGIN}\none\n{END}\n{BEGIN}\ntwo\n{END}\n"),
        ];
        for profile in broken {
            assert!(block_of(&profile).is_err(), "{profile:?}");
            assert!(with_block(&profile, "export PATH=/safe").is_err());
            assert!(without_block(&profile).is_err());
            assert!(profile.contains("after") || profile.contains("two"));
        }
    }

    #[test]
    fn updating_a_symlinked_profile_keeps_the_link_and_the_targets_mode() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("managed-zshrc");
        let link = root.path().join(".zshrc");
        std::fs::write(&target, "export EDITOR=vim\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        symlink("managed-zshrc", &link).unwrap();

        let updated = with_block(
            &read_or_empty(&link).unwrap(),
            "export PATH=/state/ulak/shim:\"$PATH\"",
        )
        .unwrap();
        write_preserving(&link, &updated).unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(std::fs::read_to_string(&target).unwrap().contains(BEGIN));
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn a_one_command_path_is_joined_as_entries_and_refuses_an_unrepresentable_one() {
        let path = path_with_shim(
            Path::new("/state/ulak/shim"),
            Some(OsStr::new("/bin:/usr/bin")),
        )
        .unwrap();
        assert_eq!(
            path_entries(&path).collect::<Vec<_>>(),
            vec![
                PathBuf::from("/state/ulak/shim"),
                PathBuf::from("/bin"),
                PathBuf::from("/usr/bin")
            ]
        );
        assert!(path_with_shim(Path::new("/state/a:b"), None).is_err());
    }

    #[test]
    fn uninstall_never_removes_the_executable_before_the_profile_reference() {
        let mine = include_str!("shim.rs");
        let start = mine.find("pub fn uninstall()").expect("uninstall exists");
        let tail = &mine[start..];
        let body = &tail[..tail.find("\npub fn status()").expect("uninstall ends")];
        let profile = body
            .find("write_preserving(&rc")
            .expect("uninstall rewrites the profile");
        let executable = body
            .find("remove_dir_all(&dir)")
            .expect("uninstall removes the stand-ins");
        assert!(
            profile < executable,
            "a failed profile write would leave PATH pointing at a removed docker"
        );
    }

    #[test]
    fn the_first_runnable_entry_on_the_path_is_the_one_reported() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("ulak-shim-path-{}", std::process::id()));
        let (first, second) = (root.join("first"), root.join("second"));
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(first.join("docker"), "").unwrap();
        std::fs::write(second.join("docker"), "").unwrap();
        std::fs::set_permissions(
            second.join("docker"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();

        let path = std::env::join_paths([&first, &second]).unwrap();
        assert_eq!(
            first_on_path("docker", &path),
            Some(second.join("docker")),
            "an unreadable entry was treated as runnable"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn no_production_code_spawns_a_local_docker() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        for entry in std::fs::read_dir(&src).expect("the source directory is readable") {
            let path = entry.expect("a source entry").path();
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).expect("a source file");
            let production = text.split("#[cfg(test)]").next().unwrap_or_default();
            for (n, line) in production.lines().enumerate() {
                if line.contains("Command::new(\"docker") && !line.contains("clap::Command") {
                    offenders.push(format!("{}:{}", path.display(), n + 1));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "production code spawns a local docker, which the installed stand-in would \
             turn into an infinite loop: {offenders:?}"
        );
    }
}
