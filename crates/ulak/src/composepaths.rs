//! Which Compose arguments name a path on THIS machine.
//!
//! `compose build` has no `--secret`; `compose run` spells its env file `--env-from-file`
//! (`--env-file` is a global, split off before `args` reaches here).

use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Read,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    File,
    Dir,
    Either,
}

#[derive(Debug, Clone)]
pub struct LocalPath {
    pub index: usize,
    pub span: Range<usize>,
    pub path: PathBuf,
    pub direction: Direction,
    pub shape: Shape,
    pub flag: &'static str,
}

/// `--index` is compose cp's only value flag; not the same set as `docker cp`.
const CP_VALUE_FLAGS: &[&str] = &["--index"];

/// Compose disables interspersed parsing for `run`: a missing value flag here ends
/// the scan at the wrong SERVICE and leaves a later `-v` unsynced.
const RUN_VALUE_FLAGS: &[&str] = &[
    "--cap-add",
    "--cap-drop",
    "--entrypoint",
    "-e",
    "--env",
    "--env-from-file",
    "-l",
    "--label",
    "--name",
    "-p",
    "--publish",
    "--pull",
    "-u",
    "--user",
    "-v",
    "--volume",
    "-w",
    "--workdir",
];

const CONFIG_VALUE_FLAGS: &[&str] = &["--format", "--hash", "-o", "--output"];

const EXPORT_VALUE_FLAGS: &[&str] = &["--index", "-o", "--output"];

/// `--pull` is a BOOLEAN on `build`, though a string on `run`, `up` and `create`.
const BUILD_VALUE_FLAGS: &[&str] = &[
    "--build-arg",
    "--builder",
    "-m",
    "--memory",
    "--provenance",
    "--sbom",
    "--ssh",
];

const BRIDGE_CONVERT_VALUE_FLAGS: &[&str] =
    &["-o", "--output", "--templates", "-t", "--transformation"];

const TRANSFORMATIONS_CREATE_VALUE_FLAGS: &[&str] = &["-f", "--from"];

/// `at`: passthrough globals are re-emitted before the subcommand, so it is not always 0.
pub fn scan(cwd: &Path, args: &[String], at: Option<usize>) -> Result<Vec<LocalPath>> {
    let Some(at) = at else {
        return Ok(Vec::new());
    };
    Ok(match args.get(at).map(String::as_str) {
        Some("cp") => cp(cwd, args, at),
        Some("run") => run(cwd, args, at),
        Some("build") => build(cwd, args, at),
        Some("bridge") => bridge(cwd, args, at),
        Some(name) if streamed_value_flags(name).is_some() => {
            let flags = streamed_value_flags(name).unwrap_or(&[]);
            output_paths(cwd, args, at + 1, flags, Shape::File)
        }
        _ => Vec::new(),
    })
}

fn streamed_value_flags(name: &str) -> Option<&'static [&'static str]> {
    match name {
        "config" => Some(CONFIG_VALUE_FLAGS),
        "export" => Some(EXPORT_VALUE_FLAGS),
        _ => None,
    }
}

/// pflag reads a repeated flag to its LAST occurrence, so every `-o` is reported,
/// including values that are not landable paths.
pub fn output_spots(args: &[String], at: Option<usize>) -> Vec<(usize, Range<usize>)> {
    let Some(at) = at else {
        return Vec::new();
    };
    let Some(flags) = args
        .get(at)
        .map(String::as_str)
        .and_then(streamed_value_flags)
    else {
        return Vec::new();
    };
    let mut spots = Vec::new();
    let parsed = walk(args, at + 1, flags, true, |flag, index, span| {
        if matches!(flag, "-o" | "--output") {
            spots.push((index, span));
        }
    });
    if parsed.help { Vec::new() } else { spots }
}

pub fn rewrite(args: &mut [String], found: &[LocalPath], to: impl Fn(&LocalPath) -> String) {
    // Sorted right-to-left: two paths can share one argument (`--ssh id=/a,/b`).
    let mut order: Vec<&LocalPath> = found.iter().collect();
    order.sort_by_key(|p| (p.index, p.span.start));
    for path in order.into_iter().rev() {
        args[path.index].replace_range(path.span.clone(), &to(path));
    }
}

fn cp(cwd: &Path, args: &[String], at: usize) -> Vec<LocalPath> {
    let parsed = walk(args, at + 1, CP_VALUE_FLAGS, true, |_, _, _| {});
    if parsed.help {
        return Vec::new();
    }
    let sides = [
        (Direction::Read, "SRC_PATH"),
        (Direction::Write, "DEST_PATH"),
    ];
    parsed
        .positionals
        .iter()
        .zip(sides)
        .filter_map(|(&index, (direction, flag))| {
            if is_service(&args[index]) {
                return None;
            }
            let whole = 0..args[index].len();
            local(cwd, args, index, whole, direction, Shape::Either, flag)
        })
        .collect()
}

fn run(cwd: &Path, args: &[String], at: usize) -> Vec<LocalPath> {
    let mut found = Vec::new();
    let parsed = walk(args, at + 1, RUN_VALUE_FLAGS, false, |flag, index, span| {
        match flag {
            "-v" | "--volume" => {
                let Some(source) = bind_source(&args[index][span.clone()]) else {
                    return;
                };
                // `source` is relative to the value and the value to the argument: both offsets.
                let at = span.start + source.start..span.start + source.end;
                found.extend(local(
                    cwd,
                    args,
                    index,
                    at,
                    Direction::Read,
                    Shape::Either,
                    flag,
                ));
            }
            // NOT `--env-file`: that is the compose global selecting the model's environment.
            "--env-from-file" => {
                found.extend(local(
                    cwd,
                    args,
                    index,
                    span,
                    Direction::Read,
                    Shape::File,
                    flag,
                ));
            }
            _ => {}
        }
    });
    if parsed.help { Vec::new() } else { found }
}

fn output_paths(
    cwd: &Path,
    args: &[String],
    from: usize,
    value_flags: &[&'static str],
    shape: Shape,
) -> Vec<LocalPath> {
    let mut found = Vec::new();
    let parsed = walk(args, from, value_flags, true, |flag, index, span| {
        let (direction, shape) = match flag {
            "-o" | "--output" => (Direction::Write, shape),
            "--templates" => (Direction::Read, Shape::Dir),
            _ => return,
        };
        found.extend(local(cwd, args, index, span, direction, shape, flag));
    });
    if parsed.help { Vec::new() } else { found }
}

fn build(cwd: &Path, args: &[String], at: usize) -> Vec<LocalPath> {
    let mut found = Vec::new();
    let parsed = walk(
        args,
        at + 1,
        BUILD_VALUE_FLAGS,
        true,
        |flag, index, span| {
            if flag != "--ssh" {
                return;
            }
            for key in ssh_keys(&args[index][span.clone()]) {
                let at = span.start + key.start..span.start + key.end;
                found.extend(local(
                    cwd,
                    args,
                    index,
                    at,
                    Direction::Read,
                    Shape::File,
                    flag,
                ));
            }
        },
    );
    if parsed.help { Vec::new() } else { found }
}

fn bridge(cwd: &Path, args: &[String], at: usize) -> Vec<LocalPath> {
    match args.get(at + 1).map(String::as_str) {
        Some("convert") => output_paths(cwd, args, at + 2, BRIDGE_CONVERT_VALUE_FLAGS, Shape::Dir),
        Some("transformations") => transformations(cwd, args, at),
        _ => Vec::new(),
    }
}

fn transformations(cwd: &Path, args: &[String], at: usize) -> Vec<LocalPath> {
    if args.get(at + 2).map(String::as_str) != Some("create") {
        return Vec::new();
    }
    let parsed = walk(
        args,
        at + 3,
        TRANSFORMATIONS_CREATE_VALUE_FLAGS,
        true,
        |_, _, _| {},
    );
    if parsed.help {
        return Vec::new();
    }
    parsed
        .positionals
        .first()
        .and_then(|&index| {
            let whole = 0..args[index].len();
            local(
                cwd,
                args,
                index,
                whole,
                Direction::Write,
                Shape::Dir,
                "PATH",
            )
        })
        .into_iter()
        .collect()
}

/// Named volumes, anonymous volumes and `~` (expanded by the remote shell) name
/// nothing on this machine.
fn bind_source(value: &str) -> Option<Range<usize>> {
    let colon = value.find(':')?;
    let source = &value[..colon];
    let here = source.starts_with('/') || source.starts_with('.');
    here.then_some(0..colon)
}

/// A bare `default` or id means the agent socket, which after forwarding is the server's.
fn ssh_keys(value: &str) -> Vec<Range<usize>> {
    let Some(eq) = value.find('=') else {
        return Vec::new();
    };
    let mut at = eq + 1;
    let mut keys = Vec::new();
    for key in value[eq + 1..].split(',') {
        keys.push(at..at + key.len());
        at += key.len() + 1;
    }
    keys
}

/// A leading `/`, `.` or `~` makes it a path however many colons it holds.
fn is_service(arg: &str) -> bool {
    if arg.starts_with('/') || arg.starts_with('.') || arg.starts_with('~') {
        return false;
    }
    match arg.split_once(':') {
        Some((service, path)) => !service.is_empty() && !path.is_empty(),
        None => false,
    }
}

fn local(
    cwd: &Path,
    args: &[String],
    index: usize,
    span: Range<usize>,
    direction: Direction,
    shape: Shape,
    flag: &'static str,
) -> Option<LocalPath> {
    let raw = &args[index][span.clone()];
    if raw.is_empty() || raw == "-" || raw.starts_with('~') {
        return None;
    }
    let path = resolve(cwd, Path::new(raw), direction);
    Some(LocalPath {
        index,
        span,
        path,
        direction,
        shape,
        flag,
    })
}

/// A Write's last component may not exist yet, so only its parent is resolved.
fn resolve(cwd: &Path, raw: &Path, direction: Direction) -> PathBuf {
    let joined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        cwd.join(raw)
    };
    if direction == Direction::Read
        && let Ok(real) = joined.canonicalize()
    {
        return real;
    }
    match (joined.parent(), joined.file_name()) {
        (Some(parent), Some(name)) => match parent.canonicalize() {
            Ok(real) => real.join(name),
            Err(_) => joined,
        },
        _ => joined,
    }
}

struct Parsed {
    positionals: Vec<usize>,
    /// Detected inside the parser: in `run web curl -h` the `-h` is the container's.
    help: bool,
}

fn walk(
    args: &[String],
    from: usize,
    value_flags: &[&'static str],
    interspersed: bool,
    mut visit: impl FnMut(&'static str, usize, Range<usize>),
) -> Parsed {
    let mut parsed = Parsed {
        positionals: Vec::new(),
        help: false,
    };
    let mut i = from;
    while i < args.len() {
        let arg = &args[i];
        // A lone `-` is a positional naming a stream, not a flag.
        if arg == "-" || !arg.starts_with('-') {
            parsed.positionals.push(i);
            if !interspersed {
                return parsed;
            }
            i += 1;
            continue;
        }
        if arg == "--" {
            parsed.positionals.extend(i + 1..args.len());
            return parsed;
        }

        if let Some(long) = arg.strip_prefix("--") {
            let name = long.split_once('=').map_or(long, |(name, _)| name);
            if name == "help" {
                parsed.help = true;
            }
            let matched = value_flags
                .iter()
                .copied()
                .find(|f| f.strip_prefix("--") == Some(name));
            let inline = long.len() > name.len();
            match matched {
                Some(flag) if inline => {
                    visit(flag, i, 2 + name.len() + 1..arg.len());
                    i += 1;
                }
                Some(flag) => {
                    if let Some(next) = args.get(i + 1) {
                        visit(flag, i + 1, 0..next.len());
                    }
                    i += 2;
                }
                None => i += 1,
            }
            continue;
        }

        let mut consumed = 1;
        for (off, ch) in arg.char_indices().skip(1) {
            if ch == 'h' {
                parsed.help = true;
            }
            let Some(flag) = value_flags
                .iter()
                .copied()
                .find(|f| f.len() == 2 && f.ends_with(ch))
            else {
                continue;
            };
            let rest = &arg[off + ch.len_utf8()..];
            if rest.is_empty() {
                if let Some(next) = args.get(i + 1) {
                    visit(flag, i + 1, 0..next.len());
                }
                consumed = 2;
            } else {
                // pflag takes an `=` straight after the flag character as
                // a separator; anywhere else it is part of the value.
                let start = off + ch.len_utf8() + usize::from(rest.starts_with('='));
                visit(flag, i, start..arg.len());
            }
            break;
        }
        i += consumed;
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    /// Canonicalized: macOS answers `/var` with `/private/var`.
    fn cwd() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().canonicalize().unwrap();
        (temp, cwd)
    }

    #[test]
    fn a_global_before_the_subcommand_does_not_hide_the_paths_it_names() {
        let (_t, cwd) = cwd();
        std::fs::create_dir(cwd.join("data")).unwrap();
        std::fs::write(cwd.join("compose.yaml"), "services: {}\n").unwrap();

        for globals in [v(&["--dry-run"]), v(&["--progress", "plain"])] {
            let mut argv = globals.clone();
            argv.extend(v(&["run", "-v", "./data:/data", "web", "true"]));
            let inv =
                crate::invocation::Invocation::rebuild_in(&cwd, &argv, Default::default()).unwrap();
            assert_eq!(
                inv.subcommand.as_deref(),
                Some("run"),
                "{globals:?} hid the subcommand itself"
            );
            // Without this the test proves nothing: the subcommand would sit at 0.
            assert_eq!(
                inv.subcommand_at,
                Some(globals.len()),
                "{globals:?} did not reach args, so this scenario is not the one it names: {:?}",
                inv.args
            );

            let found = scan(&cwd, &inv.args, inv.subcommand_at).unwrap();
            assert_eq!(
                found.len(),
                1,
                "{globals:?} hid the bind source: {found:?} from {:?}",
                inv.args
            );
            assert_eq!(found[0].path, cwd.join("data"));
            assert_eq!(
                inv.args[found[0].index], "./data:/data",
                "the span points at a different word than the one it named"
            );
        }
    }

    #[test]
    fn both_directions_of_compose_cp_find_the_local_end() {
        let (_t, cwd) = cwd();
        std::fs::write(cwd.join("local.txt"), "hi").unwrap();

        let args = v(&["cp", "./local.txt", "web:/app/local.txt"]);
        let found = scan(&cwd, &args, Some(0)).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].index, 1);
        assert_eq!(found[0].direction, Direction::Read);
        assert_eq!(found[0].flag, "SRC_PATH");
        assert_eq!(found[0].path, cwd.join("local.txt"));

        let args = v(&["cp", "web:/app/out.txt", "./out.txt"]);
        let found = scan(&cwd, &args, Some(0)).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].index, 2);
        assert_eq!(found[0].direction, Direction::Write);
        assert_eq!(found[0].flag, "DEST_PATH");
        assert_eq!(found[0].path, cwd.join("out.txt"));
    }

    #[test]
    fn a_service_reference_is_told_from_a_local_path_the_way_bridge_does() {
        assert!(is_service("web:/app"));
        assert!(is_service("a1b2c3:/etc/passwd"));
        for here in ["./a:b.txt", "/tmp/a:b", "~/x:y", "plain.txt", "-"] {
            assert!(!is_service(here), "{here} is a local path");
        }
    }

    #[test]
    fn the_index_flag_is_never_mistaken_for_a_cp_path() {
        let (_t, cwd) = cwd();
        let args = v(&["cp", "--index", "1", "web:/etc/hosts", "./hosts"]);
        let found = scan(&cwd, &args, Some(0)).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].index, 4);
        assert_eq!(found[0].direction, Direction::Write);
    }

    #[test]
    fn a_named_volume_is_daemon_state_and_stays_untouched() {
        let (_t, cwd) = cwd();
        for spec in ["cache:/x", "/data", "pgdata:/var/lib/postgresql/data:rw"] {
            let args = v(&["run", "-v", spec, "web"]);
            let found = scan(&cwd, &args, Some(0)).unwrap();
            assert!(found.is_empty(), "{spec} named nothing local: {found:?}");
        }
    }

    #[test]
    fn a_tilde_source_belongs_to_the_remote_home_and_is_left_alone() {
        let (_t, cwd) = cwd();
        let args = v(&["run", "-v", "~/keys:/keys", "web"]);
        assert!(scan(&cwd, &args, Some(0)).unwrap().is_empty());
        let args = v(&["config", "-o", "~/rendered.yaml"]);
        assert!(scan(&cwd, &args, Some(0)).unwrap().is_empty());
    }

    #[test]
    fn the_output_flag_is_found_in_all_three_spellings() {
        let (_t, cwd) = cwd();
        for spelling in [
            v(&["config", "-o", "rendered.yaml"]),
            v(&["config", "--output", "rendered.yaml"]),
            v(&["config", "--output=rendered.yaml"]),
        ] {
            let found = scan(&cwd, &spelling, Some(0)).unwrap();
            assert_eq!(found.len(), 1, "{spelling:?}");
            assert_eq!(found[0].direction, Direction::Write);
            assert_eq!(found[0].shape, Shape::File);
            assert_eq!(found[0].path, cwd.join("rendered.yaml"), "{spelling:?}");
            assert_eq!(
                &spelling[found[0].index][found[0].span.clone()],
                "rendered.yaml",
                "{spelling:?}"
            );
        }
    }

    #[test]
    fn the_run_service_boundary_hides_the_containers_own_arguments() {
        let (_t, cwd) = cwd();
        std::fs::create_dir(cwd.join("data")).unwrap();
        let args = v(&[
            "run",
            "--rm",
            "-v",
            "./data:/app",
            "web",
            "cat",
            "/etc/passwd",
            "-v",
            "/host:/nope",
        ]);
        let found = scan(&cwd, &args, Some(0)).unwrap();
        assert_eq!(found.len(), 1, "only the mount before SERVICE: {found:?}");
        assert_eq!(found[0].index, 3);
        assert_eq!(found[0].path, cwd.join("data"));
        assert_eq!(found[0].direction, Direction::Read);
    }

    #[test]
    fn a_value_flag_before_the_service_does_not_end_the_scan() {
        let (_t, cwd) = cwd();
        std::fs::create_dir(cwd.join("data")).unwrap();
        let args = v(&["run", "--name", "web", "-v", "./data:/app", "api", "sh"]);
        let found = scan(&cwd, &args, Some(0)).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].path, cwd.join("data"));
    }

    #[test]
    fn bundled_shorthand_still_yields_its_volume() {
        let (_t, cwd) = cwd();
        std::fs::create_dir(cwd.join("data")).unwrap();
        for spelling in [
            v(&["run", "-v", "./data:/app", "web"]),
            v(&["run", "-v./data:/app", "web"]),
            v(&["run", "-v=./data:/app", "web"]),
            v(&["run", "-Pv./data:/app", "web"]),
        ] {
            let found = scan(&cwd, &spelling, Some(0)).unwrap();
            assert_eq!(found.len(), 1, "{spelling:?}");
            assert_eq!(found[0].path, cwd.join("data"), "{spelling:?}");
            assert_eq!(
                &spelling[found[0].index][found[0].span.clone()],
                "./data",
                "the span covers the source alone: {spelling:?}"
            );
        }
    }

    #[test]
    fn compose_run_reads_env_from_file_not_the_compose_global_env_file() {
        let (_t, cwd) = cwd();
        std::fs::write(cwd.join("dev.env"), "A=1\n").unwrap();
        let args = v(&["run", "--env-from-file", "./dev.env", "web"]);
        let found = scan(&cwd, &args, Some(0)).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].shape, Shape::File);
        assert_eq!(found[0].direction, Direction::Read);
        assert_eq!(found[0].path, cwd.join("dev.env"));

        let args = v(&["run", "--env-file", "./dev.env", "web"]);
        assert!(scan(&cwd, &args, Some(0)).unwrap().is_empty());
    }

    #[test]
    fn the_ssh_flag_carries_every_key_after_its_equals() {
        let (_t, cwd) = cwd();
        std::fs::write(cwd.join("a.pem"), "").unwrap();
        std::fs::write(cwd.join("b.pem"), "").unwrap();
        let args = v(&["build", "--ssh", "id=./a.pem,./b.pem", "web"]);
        let found = scan(&cwd, &args, Some(0)).unwrap();
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].path, cwd.join("a.pem"));
        assert_eq!(found[1].path, cwd.join("b.pem"));
        assert_eq!(&args[found[1].index][found[1].span.clone()], "./b.pem");

        let args = v(&["build", "--ssh", "default", "web"]);
        assert!(scan(&cwd, &args, Some(0)).unwrap().is_empty());
    }

    #[test]
    fn build_has_no_secret_flag_to_confuse_with_buildx() {
        let (_t, cwd) = cwd();
        let args = v(&["build", "--secret", "id=x,src=./f", "web"]);
        assert!(scan(&cwd, &args, Some(0)).unwrap().is_empty());
    }

    #[test]
    fn bridge_convert_writes_a_directory_and_reads_its_templates() {
        let (_t, cwd) = cwd();
        std::fs::create_dir(cwd.join("tpl")).unwrap();
        let args = v(&["bridge", "convert", "-o", "out/k8s", "--templates", "./tpl"]);
        let found = scan(&cwd, &args, Some(0)).unwrap();
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].direction, Direction::Write);
        assert_eq!(found[0].shape, Shape::Dir);
        assert_eq!(found[0].path, cwd.join("out/k8s"));
        assert_eq!(found[1].direction, Direction::Read);
        assert_eq!(found[1].shape, Shape::Dir);
        assert_eq!(found[1].path, cwd.join("tpl"));
    }

    #[test]
    fn a_transformation_is_scaffolded_on_the_machine_that_asked_for_it() {
        let (_t, cwd) = cwd();
        let args = v(&["bridge", "transformations", "create", "-f", "img", "./mine"]);
        let found = scan(&cwd, &args, Some(0)).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].flag, "PATH");
        assert_eq!(found[0].direction, Direction::Write);
        assert_eq!(found[0].path, cwd.join("mine"));

        let args = v(&["bridge", "transformations", "list"]);
        assert!(scan(&cwd, &args, Some(0)).unwrap().is_empty());
    }

    #[test]
    fn a_stream_is_not_a_path_on_either_side() {
        let (_t, cwd) = cwd();
        for args in [
            v(&["cp", "web:/app/out.txt", "-"]),
            v(&["cp", "-", "web:/app/in.txt"]),
            v(&["export", "-o", "-", "web"]),
        ] {
            assert!(scan(&cwd, &args, Some(0)).unwrap().is_empty(), "{args:?}");
        }
    }

    #[test]
    fn help_never_names_a_file() {
        let (_t, cwd) = cwd();
        for args in [
            v(&["config", "--help", "-o", "rendered.yaml"]),
            v(&["cp", "-h", "./a", "web:/a"]),
        ] {
            assert!(scan(&cwd, &args, Some(0)).unwrap().is_empty(), "{args:?}");
        }
    }

    #[test]
    fn an_unknown_subcommand_claims_nothing() {
        let (_t, cwd) = cwd();
        for args in [
            v(&["up", "-d", "web"]),
            v(&["logs", "-f", "--tail", "50", "web"]),
            v(&["exec", "-w", "/app", "web", "sh"]),
            v(&["watch", "--no-up"]),
            v(&[]),
        ] {
            assert!(scan(&cwd, &args, Some(0)).unwrap().is_empty(), "{args:?}");
        }
    }

    #[test]
    fn rewriting_splices_paths_back_without_disturbing_their_neighbours() {
        let (_t, cwd) = cwd();
        std::fs::create_dir(cwd.join("data")).unwrap();
        std::fs::write(cwd.join("dev.env"), "A=1\n").unwrap();
        let mut args = v(&[
            "run",
            "--volume=./data:/app:ro",
            "--env-from-file",
            "./dev.env",
            "web",
            "sh",
        ]);
        let found = scan(&cwd, &args, Some(0)).unwrap();
        assert_eq!(found.len(), 2, "{found:?}");

        rewrite(&mut args, &found, |p| {
            format!("/srv/{}", p.path.file_name().unwrap().to_string_lossy())
        });
        assert_eq!(
            args,
            v(&[
                "run",
                "--volume=/srv/data:/app:ro",
                "--env-from-file",
                "/srv/dev.env",
                "web",
                "sh",
            ]),
            "the flag, the mount target and its options all survive"
        );
    }

    #[test]
    fn two_paths_in_one_argument_both_survive_a_rewrite() {
        let (_t, cwd) = cwd();
        std::fs::write(cwd.join("a.pem"), "").unwrap();
        std::fs::write(cwd.join("b.pem"), "").unwrap();
        // The replacement is longer than the original, so a reversed order fails.
        let mut args = v(&["build", "--ssh", "id=./a.pem,./b.pem", "web"]);
        let found = scan(&cwd, &args, Some(0)).unwrap();
        rewrite(&mut args, &found, |p| {
            format!(
                "/remote/keys/{}",
                p.path.file_name().unwrap().to_string_lossy()
            )
        });
        assert_eq!(
            args,
            v(&[
                "build",
                "--ssh",
                "id=/remote/keys/a.pem,/remote/keys/b.pem",
                "web",
            ])
        );
    }
}
