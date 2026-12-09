//! Local paths named by build flags other than the context and `-f`, which `docker.rs` owns.

use std::borrow::Cow;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use anyhow::Result;

use crate::ui::fail;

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
pub struct LocalInput {
    pub index: usize,
    pub span: Range<usize>,
    pub path: PathBuf,
    pub direction: Direction,
    pub shape: Shape,
    pub csv_quoted: bool,
    pub flag: &'static str,
}

pub fn scan(cwd: &Path, args: &[String], tail_start: usize) -> Result<Vec<LocalInput>> {
    if help_wanted(args, tail_start) {
        return Ok(Vec::new());
    }

    let mut found = Vec::new();
    let mut i = tail_start;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            break;
        }
        match classify(arg) {
            Word::Attached(carrier, at) => {
                collect(cwd, &mut found, carrier, i, at, &args[i][at..])?;
                i += 1;
            }
            Word::Detached(carrier) => {
                let value = args.get(i + 1).ok_or_else(|| {
                    fail!("{} needs a value", carrier.long)
                        .now(format!("for example: {} {}", carrier.long, carrier.example))
                        .into_err()
                })?;
                collect(cwd, &mut found, carrier, i + 1, 0, value)?;
                i += 2;
            }
            Word::Eats => i += 2,
            Word::Plain => i += 1,
        }
    }
    Ok(found)
}

pub fn rewrite(args: &mut [String], inputs: &[LocalInput], to: impl Fn(&LocalInput) -> String) {
    let mut order: Vec<&LocalInput> = inputs.iter().collect();
    order.sort_by_key(|input| std::cmp::Reverse((input.index, input.span.start)));
    for input in order {
        let mut path = to(input);
        // In a quoted CSV field docker reads `""` as one quote; a raw one would close the field early.
        if input.csv_quoted {
            path = path.replace('"', "\"\"");
        }
        args[input.index].replace_range(input.span.clone(), &path);
    }
}

pub fn positionals(args: &[String], tail_start: usize) -> Vec<usize> {
    let mut found = Vec::new();
    let mut i = tail_start;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            found.extend(i + 1..args.len());
            break;
        }
        match classify(arg) {
            Word::Attached(..) => i += 1,
            Word::Detached(_) | Word::Eats => i += 2,
            Word::Plain => {
                // A bare `-` leads with a dash but is a positional: `docker build -` reads stdin.
                if arg == "-" || !arg.starts_with('-') {
                    found.push(i);
                }
                i += 1;
            }
        }
    }
    found
}

pub struct Dockerfile {
    pub flag: String,
    pub at: Option<(usize, Range<usize>)>,
}

/// What `-f` names, in whatever spelling. The last one wins, as pflag does for a repeated string.
pub fn dockerfile(args: &[String], tail_start: usize) -> Option<Dockerfile> {
    let mut found = None;
    let mut i = tail_start;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            break;
        }
        match file_flag(arg) {
            Some(At::Here(at)) => {
                found = Some(Dockerfile {
                    flag: arg.to_string(),
                    at: Some((i, at..arg.len())),
                });
                i += 1;
                continue;
            }
            Some(At::Next) => {
                found = Some(Dockerfile {
                    flag: arg.to_string(),
                    at: args.get(i + 1).map(|value| (i + 1, 0..value.len())),
                });
                i += 2;
                continue;
            }
            None => {}
        }
        match classify(arg) {
            Word::Attached(..) | Word::Plain => i += 1,
            Word::Detached(_) | Word::Eats => i += 2,
        }
    }
    found
}

enum At {
    Here(usize),
    Next,
}

fn file_flag(arg: &str) -> Option<At> {
    if let Some(rest) = arg.strip_prefix("--") {
        return match rest.split_once('=') {
            Some(("file", _)) => Some(At::Here("--file=".len())),
            None if rest == "file" => Some(At::Next),
            _ => None,
        };
    }
    if arg.len() < 2 || !arg.starts_with('-') {
        return None;
    }
    for (pos, ch) in arg.char_indices().skip(1) {
        if BOOL_SHORTS.contains(&ch) {
            continue;
        }
        if ch != 'f' {
            return None;
        }
        let after = pos + ch.len_utf8();
        let tail = &arg[after..];
        return match tail.is_empty() {
            true => Some(At::Next),
            // pflag strips exactly one `=`: `-f=x` names `x` and `-f==x` names `=x`.
            false if tail.starts_with('=') => Some(At::Here(after + 1)),
            false => Some(At::Here(after)),
        };
    }
    None
}

/// Ambiguous spellings fall towards building: a missed help request costs a sync, an invented one
/// skips it and builds on the wrong machine.
pub fn help_wanted(args: &[String], tail_start: usize) -> bool {
    let mut i = tail_start;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            return false;
        }
        if asks_for_help(arg) {
            return true;
        }
        match classify(arg) {
            Word::Attached(..) | Word::Plain => i += 1,
            Word::Detached(_) | Word::Eats => i += 2,
        }
    }
    false
}

const TRUE_WORDS: &[&str] = &["1", "t", "T", "TRUE", "true", "True"];

fn asks_for_help(arg: &str) -> bool {
    if let Some(rest) = arg.strip_prefix("--") {
        return match rest.split_once('=') {
            Some(("help", value)) => TRUE_WORDS.contains(&value),
            None => rest == "help",
            _ => false,
        };
    }
    // `-h` bundles only while the bundle is still booleans: in `-fh` the `h` is the Dockerfile.
    if arg.len() < 2 || !arg.starts_with('-') {
        return false;
    }
    arg.chars()
        .skip(1)
        .take_while(|ch| BOOL_SHORTS.contains(ch))
        .any(|ch| ch == 'h')
}

struct Carrier {
    long: &'static str,
    short: Option<char>,
    find: fn(&str) -> Result<Vec<Found>, NotCsv>,
    strict: bool,
    example: &'static str,
}

struct Found {
    span: Range<usize>,
    direction: Direction,
    shape: Shape,
    csv_quoted: bool,
}

const CARRIERS: &[Carrier] = &[
    Carrier {
        long: "--secret",
        short: None,
        find: secret,
        strict: true,
        example: "id=npm,src=./.npmrc",
    },
    Carrier {
        long: "--ssh",
        short: None,
        find: ssh,
        strict: true,
        example: "default",
    },
    Carrier {
        long: "--build-context",
        short: None,
        find: build_context,
        strict: true,
        example: "vendor=./vendor",
    },
    // A missing local cache is a cache miss to Docker, not a failure.
    Carrier {
        long: "--cache-from",
        short: None,
        find: cache_from,
        strict: false,
        example: "type=local,src=./cache",
    },
    Carrier {
        long: "--cache-to",
        short: None,
        find: cache_to,
        strict: true,
        example: "type=local,dest=./cache",
    },
    Carrier {
        long: "--output",
        short: Some('o'),
        find: output,
        strict: true,
        example: "type=local,dest=./dist",
    },
    Carrier {
        long: "--iidfile",
        short: None,
        find: written_file,
        strict: true,
        example: "./image-id.txt",
    },
    Carrier {
        long: "--metadata-file",
        short: None,
        find: written_file,
        strict: true,
        example: "./metadata.json",
    },
    // Not strict: the client resolves this against the context, not cwd, so a missing file here
    // proves nothing. See `policy`.
    Carrier {
        long: "--policy",
        short: None,
        find: policy,
        strict: false,
        example: "filename=policy.rego",
    },
];

/// Includes the hidden flags `--help` omits (buildx keeps classic no-ops, which still eat a word).
/// `--provenance` and `--sbom` take a value; booleans are deliberately absent.
const VALUE_FLAGS: &[&str] = &[
    "--add-host",
    "--allow",
    "--annotation",
    "--attest",
    "--build-arg",
    "--build-context",
    "--builder",
    "--cache-from",
    "--cache-to",
    "--call",
    "--cgroup-parent",
    "--cpu-period",
    "--cpu-quota",
    "--cpu-shares",
    "--cpuset-cpus",
    "--cpuset-mems",
    "--file",
    "--iidfile",
    "--isolation",
    "--label",
    "--memory",
    "--memory-swap",
    "--metadata-file",
    "--network",
    "--no-cache-filter",
    "--output",
    "--platform",
    "--policy",
    "--print",
    "--progress",
    "--provenance",
    "--sbom",
    "--secret",
    "--security-opt",
    "--shm-size",
    "--ssh",
    "--tag",
    "--target",
    "--ulimit",
];

/// Swept over every letter a–z and A–Z: `-m` and `-c` are the hidden `--memory` and `--cpu-shares`.
const VALUE_SHORTS: &[char] = &['c', 'f', 'm', 'o', 't'];

const BOOL_SHORTS: &[char] = &['D', 'q', 'h'];

enum Word {
    Attached(&'static Carrier, usize),
    Detached(&'static Carrier),
    Eats,
    Plain,
}

fn classify(arg: &str) -> Word {
    if let Some(rest) = arg.strip_prefix("--") {
        let (name, value_at) = match rest.find('=') {
            Some(eq) => (&rest[..eq], Some("--".len() + eq + 1)),
            None => (rest, None),
        };
        if let Some(carrier) = CARRIERS.iter().find(|c| c.long["--".len()..] == *name) {
            return match value_at {
                Some(at) => Word::Attached(carrier, at),
                None => Word::Detached(carrier),
            };
        }
        if value_at.is_none() && VALUE_FLAGS.contains(&arg) {
            return Word::Eats;
        }
        return Word::Plain;
    }

    if arg.len() > 1 && arg.starts_with('-') {
        for (pos, ch) in arg.char_indices().skip(1) {
            if BOOL_SHORTS.contains(&ch) {
                continue;
            }
            if !VALUE_SHORTS.contains(&ch) {
                return Word::Plain;
            }
            let after = pos + ch.len_utf8();
            let tail = &arg[after..];
            let at = if tail.starts_with('=') {
                after + 1
            } else {
                after
            };
            let carrier = CARRIERS.iter().find(|c| c.short == Some(ch));
            return match (carrier, tail.is_empty()) {
                (Some(carrier), true) => Word::Detached(carrier),
                (Some(carrier), false) => Word::Attached(carrier, at),
                (None, true) => Word::Eats,
                (None, false) => Word::Plain,
            };
        }
    }
    Word::Plain
}

fn collect(
    cwd: &Path,
    out: &mut Vec<LocalInput>,
    carrier: &'static Carrier,
    index: usize,
    offset: usize,
    value: &str,
) -> Result<()> {
    let found = (carrier.find)(value).map_err(|NotCsv(why)| csv_error(carrier.long, value, why))?;
    for found in found {
        let raw = &value[found.span.clone()];
        // Inside a quoted field `""` is one quote: resolve the unescaped path, but keep the span on the
        // escaped bytes a rewrite splices into.
        let raw = match found.csv_quoted && raw.contains('"') {
            true => Cow::Owned(raw.replace("\"\"", "\"")),
            false => Cow::Borrowed(raw),
        };
        out.push(LocalInput {
            index,
            span: offset + found.span.start..offset + found.span.end,
            path: resolve(cwd, &raw, &found, carrier)?,
            direction: found.direction,
            shape: found.shape,
            csv_quoted: found.csv_quoted,
            flag: carrier.long,
        });
    }
    Ok(())
}

/// `~` is deliberately not expanded: buildx stats a literal `~`, and Ulak must not succeed where
/// the same local command fails.
fn resolve(cwd: &Path, raw: &str, found: &Found, carrier: &Carrier) -> Result<PathBuf> {
    let joined = match Path::new(raw) {
        p if p.is_absolute() => p.to_path_buf(),
        p => cwd.join(p),
    };
    if found.direction == Direction::Write {
        return Ok(folded(&joined));
    }
    match joined.canonicalize() {
        Ok(path) => Ok(path),
        Err(_) if !carrier.strict => Ok(folded(&joined)),
        Err(_) => {
            let hint = if raw.starts_with('~') {
                "docker does not expand `~` inside a flag value — write $HOME/… instead"
            } else {
                "check the path: docker reads it on this machine, not on the server"
            };
            Err(fail!(
                "{} names {}, which is not on this machine",
                carrier.long,
                joined.display()
            )
            .now(hint)
            .into_err())
        }
    }
}

/// Written paths cannot be canonicalized, but a surviving `..` would defeat `starts_with` checks.
pub(crate) fn folded(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            part => out.push(part),
        }
    }
    out
}

/// With `type=env`, or no `src`, buildx reads an environment variable and names nothing on disk.
fn secret(value: &str) -> Result<Vec<Found>, NotCsv> {
    let fields = fields(value)?;
    if fields.iter().any(|f| f.is("type") && f.value == "env") {
        return Ok(Vec::new());
    }
    Ok(fields
        .iter()
        .filter(|f| f.is("src") || f.is("source"))
        .map(|f| Found {
            span: f.span.clone(),
            direction: Direction::Read,
            shape: Shape::File,
            csv_quoted: f.quoted,
        })
        .collect())
}

/// Not a CSV value: buildx splits on plain commas and keeps quotes in the name it stats.
fn ssh(value: &str) -> Result<Vec<Found>, NotCsv> {
    let Some(eq) = value.find('=') else {
        return Ok(Vec::new());
    };
    let mut at = eq + 1;
    let mut found = Vec::new();
    for key in value[eq + 1..].split(',') {
        let span = at..at + key.len();
        at += key.len() + 1;
        if !key.is_empty() {
            found.push(Found {
                span,
                direction: Direction::Read,
                shape: Shape::File,
                csv_quoted: false,
            });
        }
    }
    Ok(found)
}

/// Not a CSV value: quoting the field whole is refused by Docker.
fn build_context(value: &str) -> Result<Vec<Found>, NotCsv> {
    let Some(eq) = value.find('=') else {
        return Ok(Vec::new());
    };
    let at = eq + 1;
    let raw = &value[at..];

    // An OCI layout is a local directory the client reads; only the directory is spanned, so a
    // `:tag@digest` survives. Docker reports a missing one only when the context is referenced.
    if let Some(rest) = raw.strip_prefix(OCI_LAYOUT) {
        let start = at + OCI_LAYOUT.len();
        let dir = rest.split('@').next().unwrap_or(rest);
        let dir = dir.split(':').next().unwrap_or(dir);
        if dir.is_empty() {
            return Ok(Vec::new());
        }
        return Ok(vec![Found {
            span: start..start + dir.len(),
            direction: Direction::Read,
            shape: Shape::Dir,
            csv_quoted: false,
        }]);
    }
    if resolved_elsewhere(raw) {
        return Ok(Vec::new());
    }
    Ok(vec![Found {
        span: at..value.len(),
        direction: Direction::Read,
        shape: Shape::Either,
        csv_quoted: false,
    }])
}

const OCI_LAYOUT: &str = "oci-layout://";

/// No wider than buildkit's prefix list: a bare `alpine:latest` is stat'ed as a path by the client.
fn resolved_elsewhere(raw: &str) -> bool {
    const ELSEWHERE: &[&str] = &[
        "http://",
        "https://",
        "git://",
        "git@",
        "github.com/",
        "docker-image://",
        "target:",
    ];
    ELSEWHERE.iter().any(|prefix| raw.starts_with(prefix))
}

fn cache_from(value: &str) -> Result<Vec<Found>, NotCsv> {
    cache(value, "src", Direction::Read)
}

fn cache_to(value: &str) -> Result<Vec<Found>, NotCsv> {
    cache(value, "dest", Direction::Write)
}

fn cache(value: &str, key: &str, direction: Direction) -> Result<Vec<Found>, NotCsv> {
    let fields = fields(value)?;
    if !fields.iter().any(|f| f.is("type") && f.value == "local") {
        return Ok(Vec::new());
    }
    Ok(fields
        .iter()
        .filter(|f| f.is(key))
        .map(|f| Found {
            span: f.span.clone(),
            direction,
            shape: Shape::Dir,
            csv_quoted: f.quoted,
        })
        .collect())
}

fn output(value: &str) -> Result<Vec<Found>, NotCsv> {
    let fields = fields(value)?;
    // Buildx's rule: one field that came through the CSV reader unchanged and lacks `type=` is the
    // destination, so a quoted field is not. A bare `-` is tar to stdout.
    if fields.len() == 1 && !fields[0].quoted && !value.starts_with("type=") {
        if value.is_empty() || value == "-" {
            return Ok(Vec::new());
        }
        return Ok(vec![Found {
            span: 0..value.len(),
            direction: Direction::Write,
            shape: Shape::Dir,
            csv_quoted: false,
        }]);
    }
    let kind = fields
        .iter()
        .find(|f| f.is("type"))
        .map_or("", |f| f.value.as_ref());
    // `tar=false`/`tar=0` (Go `ParseBool`) makes `docker`/`oci` write a directory, not a file.
    // Must agree with `bake.rs::writes_a_directory`.
    let unpacked = fields
        .iter()
        .find(|f| f.is("tar"))
        .is_some_and(|f| !crate::runspec::flag_bool(&f.value));
    let writes_a_directory = kind == "local" || (matches!(kind, "docker" | "oci") && unpacked);
    Ok(fields
        .iter()
        .filter(|f| f.is("dest") && f.value != "-")
        .map(|f| Found {
            span: f.span.clone(),
            direction: Direction::Write,
            shape: if writes_a_directory {
                Shape::Dir
            } else {
                Shape::File
            },
            csv_quoted: f.quoted,
        })
        .collect())
}

/// The client resolves these against the context root, not cwd, so the carrier is not strict;
/// in the ordinary case the file is inside the synced context anyway.
fn policy(value: &str) -> Result<Vec<Found>, NotCsv> {
    Ok(fields(value)?
        .iter()
        .filter(|f| f.is("filename"))
        .map(|f| Found {
            span: f.span.clone(),
            direction: Direction::Read,
            shape: Shape::File,
            csv_quoted: f.quoted,
        })
        .collect())
}

/// A failed build writes neither, but buildx creates `--iidfile` empty when no image is produced
/// (`type=cacheonly`, `--call check`), even on some non-zero exits.
fn written_file(value: &str) -> Result<Vec<Found>, NotCsv> {
    if value.is_empty() || value == "-" {
        return Ok(Vec::new());
    }
    Ok(vec![Found {
        span: 0..value.len(),
        direction: Direction::Write,
        shape: Shape::File,
        csv_quoted: false,
    }])
}

struct Field<'a> {
    key: Cow<'a, str>,
    value: Cow<'a, str>,
    span: Range<usize>,
    quoted: bool,
}

impl Field<'_> {
    fn is(&self, key: &str) -> bool {
        self.key.trim().eq_ignore_ascii_case(key)
    }
}

/// A CSV record, as docker reads it: a quoted field may hold commas and `""` is one quote.
/// Shapes Docker refuses are refused here rather than half-read.
fn fields(value: &str) -> Result<Vec<Field<'_>>, NotCsv> {
    let bytes = value.as_bytes();
    let mut fields = Vec::new();
    let mut i = 0;
    loop {
        let start = i;
        let quoted = bytes.get(i) == Some(&b'"');
        let content = if quoted {
            i += 1;
            let from = i;
            loop {
                let Some(rel) = bytes[i..].iter().position(|b| *b == b'"') else {
                    return Err(NotCsv("a quoted field is never closed"));
                };
                i += rel + 1;
                if bytes.get(i) != Some(&b'"') {
                    break;
                }
                i += 1;
            }
            &value[from..i - 1]
        } else {
            let end = bytes[i..]
                .iter()
                .position(|b| *b == b',')
                .map_or(bytes.len(), |p| i + p);
            let text = &value[i..end];
            if text.contains('"') {
                return Err(NotCsv("a field holds a quote it did not open with"));
            }
            i = end;
            text
        };
        // Find `=` in the original bytes: a doubled quote ahead of it would shift the span.
        let at = start + usize::from(quoted);
        fields.push(match content.find('=') {
            Some(eq) => Field {
                key: unescape(&content[..eq], quoted),
                value: unescape(&content[eq + 1..], quoted),
                span: at + eq + 1..at + content.len(),
                quoted,
            },
            None => Field {
                key: Cow::Borrowed(""),
                value: unescape(content, quoted),
                span: at..at + content.len(),
                quoted,
            },
        });
        match bytes.get(i) {
            None => return Ok(fields),
            Some(&b',') => i += 1,
            Some(_) => return Err(NotCsv("a quoted field carries on after its closing quote")),
        }
    }
}

fn unescape(text: &str, quoted: bool) -> Cow<'_, str> {
    match quoted && text.contains('"') {
        true => Cow::Owned(text.replace("\"\"", "\"")),
        false => Cow::Borrowed(text),
    }
}

struct NotCsv(&'static str);

fn csv_error(flag: &str, value: &str, why: &str) -> anyhow::Error {
    fail!("{flag} {value} is not something docker can read: {why}")
        .now("a field holding a comma is quoted WHOLE — \"src=./a,b\" — and a quote inside one is doubled")
        .now("ulak stops here rather than guess where the path ends, because a guess is the wrong machine's filesystem")
        .into_err()
}

pub struct Grammar {
    pub values: &'static [(&'static str, Option<char>)],
    pub switches: &'static [(&'static str, Option<char>)],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flag {
    pub long: &'static str,
    pub typed: String,
    pub value: Option<(usize, Range<usize>)>,
}

#[derive(Debug, Default)]
pub struct Words {
    pub flags: Vec<Flag>,
    pub positionals: Vec<usize>,
}

impl Words {
    pub fn last(&self, longs: &[&str]) -> Option<&Flag> {
        self.flags.iter().rev().find(|f| longs.contains(&f.long))
    }

    pub fn on(&self, args: &[String], long: &str) -> bool {
        match self.last(&[long]) {
            None => false,
            Some(Flag { value: None, .. }) => true,
            Some(Flag {
                value: Some((i, span)),
                ..
            }) => TRUE_WORDS.contains(&&args[*i][span.clone()]),
        }
    }
}

pub fn read(args: &[String], tail_start: usize, grammar: &Grammar) -> Words {
    let mut out = Words::default();
    let mut i = tail_start;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            out.positionals.extend(i + 1..args.len());
            break;
        }
        if let Some(rest) = arg.strip_prefix("--") {
            let (name, value_at) = match rest.find('=') {
                Some(eq) => (&rest[..eq], Some("--".len() + eq + 1)),
                None => (rest, None),
            };
            let long_of = |table: &'static [(&'static str, Option<char>)]| {
                table.iter().map(|(l, _)| *l).find(|l| l[2..] == *name)
            };
            if let Some(long) = long_of(grammar.values) {
                let value = match value_at {
                    Some(at) => Some((i, at..arg.len())),
                    None => args.get(i + 1).map(|v| (i + 1, 0..v.len())),
                };
                out.flags.push(Flag {
                    long,
                    typed: format!("--{name}"),
                    value,
                });
                i += if value_at.is_some() { 1 } else { 2 };
                continue;
            }
            if let Some(long) = long_of(grammar.switches) {
                out.flags.push(Flag {
                    long,
                    typed: format!("--{name}"),
                    value: value_at.map(|at| (i, at..arg.len())),
                });
            }
            i += 1;
            continue;
        }
        if arg == "-" || !arg.starts_with('-') {
            out.positionals.push(i);
            i += 1;
            continue;
        }
        let short = |table: &'static [(&'static str, Option<char>)], ch: char| {
            table.iter().find(|(_, s)| *s == Some(ch)).map(|(l, _)| *l)
        };
        let mut step = 1;
        for (pos, ch) in arg.char_indices().skip(1) {
            if let Some(long) = short(grammar.switches, ch) {
                out.flags.push(Flag {
                    long,
                    typed: format!("-{ch}"),
                    value: None,
                });
                continue;
            }
            let Some(long) = short(grammar.values, ch) else {
                break;
            };
            let after = pos + ch.len_utf8();
            let tail = &arg[after..];
            let value = if tail.is_empty() {
                step = 2;
                args.get(i + 1).map(|v| (i + 1, 0..v.len()))
            } else {
                let at = if tail.starts_with('=') {
                    after + 1
                } else {
                    after
                };
                Some((i, at..arg.len()))
            };
            out.flags.push(Flag {
                long,
                typed: format!("-{ch}"),
                value,
            });
            break;
        }
        i += step;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    fn project() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        for dir in ["keys", "cache", "vendor", "layout"] {
            std::fs::create_dir(root.join(dir)).unwrap();
        }
        for file in [".npmrc", "policy.json", "keys/id_rsa", "keys/id_ed25519"] {
            std::fs::write(root.join(file), "x\n").unwrap();
        }
        (temp, root)
    }

    fn shape_of(cwd: &Path, args: &[&str]) -> Vec<(&'static str, Direction, Shape)> {
        scan(cwd, &v(args), 1)
            .unwrap()
            .iter()
            .map(|i| (i.flag, i.direction, i.shape))
            .collect()
    }

    #[test]
    fn every_flag_that_names_a_local_path_is_found_in_argv_order() {
        let (_temp, cwd) = project();
        let args = v(&[
            "build",
            "--secret",
            "id=npm,src=./.npmrc",
            "--ssh",
            "github=keys/id_ed25519",
            "--build-context",
            "vendor=./vendor",
            "--cache-from",
            "type=local,src=./cache",
            "--cache-to",
            "type=local,dest=./cache",
            "--output",
            "type=local,dest=./dist",
            "--iidfile",
            "./iid.txt",
            "--metadata-file",
            "./meta.json",
            "--policy",
            "filename=./policy.json",
            "-t",
            "api",
            ".",
        ]);

        let found = scan(&cwd, &args, 1).unwrap();

        let seen: Vec<_> = found
            .iter()
            .map(|i| (i.flag, i.direction, i.shape))
            .collect();
        assert_eq!(
            seen,
            vec![
                ("--secret", Direction::Read, Shape::File),
                ("--ssh", Direction::Read, Shape::File),
                ("--build-context", Direction::Read, Shape::Either),
                ("--cache-from", Direction::Read, Shape::Dir),
                ("--cache-to", Direction::Write, Shape::Dir),
                ("--output", Direction::Write, Shape::Dir),
                ("--iidfile", Direction::Write, Shape::File),
                ("--metadata-file", Direction::Write, Shape::File),
                ("--policy", Direction::Read, Shape::File),
            ]
        );
        assert_eq!(found[0].path, cwd.join(".npmrc"));
        assert_eq!(
            found[5].path,
            cwd.join("dist"),
            "a written path need not exist"
        );
        assert!(found.iter().all(|i| i.index < args.len() - 3));
    }

    #[test]
    fn the_context_and_the_dockerfile_stay_with_docker_rs() {
        let (_temp, cwd) = project();
        for spelling in [
            vec!["build", "-f", "Dockerfile", "."],
            vec!["build", "--file", "Dockerfile", "."],
            vec!["build", "--file=Dockerfile", "."],
            vec!["build", "-fDockerfile", "."],
            vec!["build", "-f=Dockerfile", "."],
        ] {
            assert!(
                scan(&cwd, &v(&spelling), 1).unwrap().is_empty(),
                "{spelling:?}"
            );
        }
    }

    #[test]
    fn a_flag_reaches_the_same_path_in_every_spelling_docker_accepts() {
        let (_temp, cwd) = project();
        for spelling in [
            vec!["build", "--output", "type=local,dest=./dist", "."],
            vec!["build", "--output=type=local,dest=./dist", "."],
            vec!["build", "-o", "./dist", "."],
            vec!["build", "-o./dist", "."],
            vec!["build", "-o=./dist", "."],
            vec!["build", "-qo", "./dist", "."],
        ] {
            let found = scan(&cwd, &v(&spelling), 1).unwrap();
            assert_eq!(found.len(), 1, "{spelling:?}");
            assert_eq!(found[0].path, cwd.join("dist"), "{spelling:?}");
            assert_eq!(found[0].direction, Direction::Write, "{spelling:?}");
        }
    }

    #[test]
    fn a_secret_finds_its_file_whichever_way_round_it_is_written() {
        let (_temp, cwd) = project();
        for value in [
            "id=npm,src=./.npmrc",
            "src=./.npmrc,id=npm",
            "id=npm,source=./.npmrc",
            "source=./.npmrc,id=npm",
            "id=npm,type=file,src=./.npmrc",
        ] {
            let found = scan(&cwd, &v(&["build", "--secret", value, "."]), 1).unwrap();
            assert_eq!(found.len(), 1, "{value}");
            assert_eq!(found[0].path, cwd.join(".npmrc"), "{value}");
        }
    }

    fn comma_project() -> (tempfile::TempDir, PathBuf) {
        let (temp, root) = project();
        std::fs::create_dir(root.join("a,b")).unwrap();
        std::fs::write(root.join("a,b/f"), "x\n").unwrap();
        (temp, root)
    }

    #[test]
    fn a_path_holding_a_comma_is_quoted_whole_and_still_found() {
        let (_temp, cwd) = comma_project();
        for (flag, value, path, direction, after) in [
            (
                "--secret",
                r#"id=t,"src=./a,b/f""#,
                "a,b/f",
                Direction::Read,
                r#"id=t,"src=/srv/x,y""#,
            ),
            (
                "--cache-from",
                r#"type=local,"src=./a,b""#,
                "a,b",
                Direction::Read,
                r#"type=local,"src=/srv/x,y""#,
            ),
            (
                "--cache-to",
                r#"type=local,"dest=./a,b""#,
                "a,b",
                Direction::Write,
                r#"type=local,"dest=/srv/x,y""#,
            ),
            (
                "--output",
                r#"type=local,"dest=./a,b""#,
                "a,b",
                Direction::Write,
                r#"type=local,"dest=/srv/x,y""#,
            ),
            (
                "--policy",
                r#""filename=./a,b/f""#,
                "a,b/f",
                Direction::Read,
                r#""filename=/srv/x,y""#,
            ),
        ] {
            let mut args = v(&["build", flag, value, "."]);
            let found = scan(&cwd, &args, 1).unwrap();
            assert_eq!(found.len(), 1, "{flag} {value}");
            assert_eq!(found[0].path, cwd.join(path), "{flag} {value}");
            assert_eq!(found[0].direction, direction, "{flag} {value}");
            rewrite(&mut args, &found, |_| "/srv/x,y".to_string());
            assert_eq!(args[2], after, "{flag} {value}");
        }
    }

    #[test]
    fn a_doubled_quote_is_one_quote_in_the_path_and_goes_back_doubled() {
        let (_temp, cwd) = project();
        std::fs::write(cwd.join("a\"b"), "x\n").unwrap();
        let mut args = v(&["build", "--secret", r#"id=t,"src=./a""b""#, "."]);

        let found = scan(&cwd, &args, 1).unwrap();

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, cwd.join("a\"b"));
        rewrite(&mut args, &found, |input| {
            format!("/srv/{}", input.path.file_name().unwrap().to_string_lossy())
        });
        assert_eq!(args[2], r#"id=t,"src=/srv/a""b""#);
    }

    #[test]
    fn a_value_docker_cannot_read_as_csv_is_refused_rather_than_half_read() {
        let (_temp, cwd) = comma_project();
        for value in [
            r#"id=t,src="./a,b/f""#,
            r#"id=t,"src=./a,b/f"#,
            r#"id=t,"src=./a"x"#,
        ] {
            let err = scan(&cwd, &v(&["build", "--secret", value, "."]), 1).unwrap_err();
            assert!(err.to_string().contains("--secret"), "{value}: {err}");
        }
        assert_eq!(
            scan(
                &cwd,
                &v(&["build", "--secret", r#"id=t,"src=./a,b/f""#, "."]),
                1
            )
            .unwrap()
            .len(),
            1
        );
    }

    #[test]
    fn an_output_field_that_lost_its_quotes_is_not_the_shorthand_destination() {
        let (_temp, cwd) = project();
        for value in [r#""./out1""#, "./o,c"] {
            assert!(
                scan(&cwd, &v(&["build", "-o", value, "."]), 1)
                    .unwrap()
                    .is_empty(),
                "{value}"
            );
        }
    }

    #[test]
    fn an_environment_secret_names_no_file_even_when_it_says_src() {
        let (_temp, cwd) = project();
        for value in [
            "type=env,id=npm,src=NPM_TOKEN",
            "id=npm,type=env,src=NPM_TOKEN",
            "type=env,id=npm",
            "id=NPM_TOKEN",
        ] {
            assert!(
                scan(&cwd, &v(&["build", "--secret", value, "."]), 1)
                    .unwrap()
                    .is_empty(),
                "{value}"
            );
        }
    }

    #[test]
    fn a_bare_ssh_default_forwards_the_agent_and_not_a_file() {
        let (_temp, cwd) = project();
        for value in ["default", "github"] {
            assert!(
                scan(&cwd, &v(&["build", "--ssh", value, "."]), 1)
                    .unwrap()
                    .is_empty(),
                "{value}"
            );
        }
    }

    #[test]
    fn one_ssh_value_can_carry_several_keys() {
        let (_temp, cwd) = project();
        let args = v(&["build", "--ssh", "gh=keys/id_rsa,keys/id_ed25519", "."]);

        let found = scan(&cwd, &args, 1).unwrap();

        assert_eq!(found.len(), 2);
        assert_eq!(found[0].path, cwd.join("keys/id_rsa"));
        assert_eq!(found[1].path, cwd.join("keys/id_ed25519"));
        assert_eq!(found[0].index, found[1].index);
        for (input, key) in found.iter().zip(["keys/id_rsa", "keys/id_ed25519"]) {
            assert_eq!(&args[input.index][input.span.clone()], key);
        }
    }

    #[test]
    fn rewriting_two_paths_in_one_argument_leaves_both_of_them_right() {
        let (_temp, cwd) = project();
        let mut args = v(&[
            "build",
            "--ssh",
            "gh=keys/id_rsa,keys/id_ed25519",
            "--secret",
            "id=npm,src=./.npmrc",
            "-t",
            "api",
            ".",
        ]);

        let found = scan(&cwd, &args, 1).unwrap();
        rewrite(&mut args, &found, |input| {
            format!("/srv/{}", input.path.file_name().unwrap().to_string_lossy())
        });

        assert_eq!(args[2], "gh=/srv/id_rsa,/srv/id_ed25519");
        assert_eq!(args[4], "id=npm,src=/srv/.npmrc");
        assert_eq!(args[6], "api");
        assert_eq!(args[7], ".");
    }

    #[test]
    fn a_remote_build_context_is_not_a_local_path() {
        let (_temp, cwd) = project();
        for value in [
            "src=https://github.com/x/y.git",
            "src=http://example.invalid/ctx.tar",
            "src=git://example.invalid/x.git",
            "src=git@example.invalid:x/y.git",
            "src=github.com/x/y",
            "img=docker-image://alpine:latest",
            "base=target:builder",
            "./vendor",
        ] {
            assert!(
                scan(&cwd, &v(&["build", "--build-context", value, "."]), 1)
                    .unwrap()
                    .is_empty(),
                "{value}"
            );
        }
    }

    #[test]
    fn an_oci_layout_build_context_is_a_local_directory_behind_a_url() {
        let (_temp, cwd) = project();
        let found = scan(
            &cwd,
            &v(&[
                "build",
                "--build-context",
                "base=oci-layout://./layout:v1@sha256:abc",
                ".",
            ]),
            1,
        )
        .unwrap();

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, cwd.join("layout"));
        assert_eq!(found[0].shape, Shape::Dir);
        let mut args = v(&[
            "build",
            "--build-context",
            "base=oci-layout://./layout:v1@sha256:abc",
            ".",
        ]);
        rewrite(&mut args, &found, |_| "/srv/layout".into());
        assert_eq!(args[2], "base=oci-layout:///srv/layout:v1@sha256:abc");
    }

    #[test]
    fn a_cache_that_is_not_on_this_machine_names_no_path() {
        let (_temp, cwd) = project();
        for value in [
            "type=registry,ref=user/app:cache",
            "type=gha,scope=build",
            "type=s3,bucket=b,region=r",
            "type=inline",
            "user/app:cache",
        ] {
            assert!(shape_of(&cwd, &["build", "--cache-from", value, "."]).is_empty());
            assert!(shape_of(&cwd, &["build", "--cache-to", value, "."]).is_empty());
        }
    }

    #[test]
    fn a_missing_local_cache_is_a_cache_miss_and_not_an_error() {
        let (_temp, cwd) = project();
        let found = scan(
            &cwd,
            &v(&["build", "--cache-from", "type=local,src=./cold", "."]),
            1,
        )
        .unwrap();

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, cwd.join("cold"));
    }

    #[test]
    fn a_read_that_is_not_here_is_reported_and_a_write_that_is_not_is_normal() {
        let (_temp, cwd) = project();
        let err = scan(
            &cwd,
            &v(&["build", "--secret", "id=npm,src=./gone.npmrc", "."]),
            1,
        )
        .unwrap_err();
        assert!(err.to_string().contains("gone.npmrc"), "{err}");

        let found = scan(
            &cwd,
            &v(&["build", "--iidfile", "./out/iid.txt", "-o", "./dist", "."]),
            1,
        )
        .unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].path, cwd.join("out/iid.txt"));
    }

    #[test]
    fn a_tilde_is_left_alone_because_docker_leaves_it_alone() {
        let (_temp, cwd) = project();
        let err = scan(
            &cwd,
            &v(&["build", "--secret", "id=npm,src=~/.npmrc", "."]),
            1,
        )
        .unwrap_err();

        assert!(err.to_string().contains('~'), "{err}");
    }

    #[test]
    fn an_output_with_no_type_is_a_directory_however_it_is_named() {
        let (_temp, cwd) = project();
        for value in ["./dist", "./out.tar"] {
            let found = scan(&cwd, &v(&["build", "-o", value, "."]), 1).unwrap();
            assert_eq!(found[0].shape, Shape::Dir, "{value}");
        }
        for (value, shape) in [
            ("type=local,dest=./dist", Shape::Dir),
            ("type=tar,dest=./out.tar", Shape::File),
            ("type=oci,dest=./out.tar", Shape::File),
            ("type=docker,dest=./out.tar", Shape::File),
            ("type=oci,dest=./out-tree,tar=false", Shape::Dir),
            ("type=oci,dest=./out-tree,tar=0", Shape::Dir),
            ("type=docker,dest=./out-tree,tar=false", Shape::Dir),
            ("type=oci,dest=./out.tar,tar=true", Shape::File),
        ] {
            let found = scan(&cwd, &v(&["build", "--output", value, "."]), 1).unwrap();
            assert_eq!(found[0].shape, shape, "{value}");
        }
    }

    #[test]
    fn an_output_that_is_already_a_stream_writes_no_local_file() {
        let (_temp, cwd) = project();
        for value in ["-", "type=tar,dest=-", "type=registry", "type=cacheonly"] {
            assert!(
                scan(&cwd, &v(&["build", "-o", value, "."]), 1)
                    .unwrap()
                    .is_empty(),
                "{value}"
            );
        }
    }

    #[test]
    fn a_policy_value_can_pin_more_than_one_file() {
        let (_temp, cwd) = project();
        std::fs::write(cwd.join("extra.json"), "{}\n").unwrap();
        let found = scan(
            &cwd,
            &v(&[
                "build",
                "--policy",
                "filename=./policy.json,filename=./extra.json,strict=true",
                ".",
            ]),
            1,
        )
        .unwrap();

        assert_eq!(found.len(), 2);
        assert_eq!(found[0].path, cwd.join("policy.json"));
        assert_eq!(found[1].path, cwd.join("extra.json"));
    }

    #[test]
    fn a_policy_file_is_the_contexts_to_find_and_not_this_modules_to_refuse() {
        let (_temp, cwd) = project();
        let found = scan(
            &cwd,
            &v(&["build", "--policy", "filename=pol.rego", "./ctx"]),
            1,
        )
        .unwrap();

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, cwd.join("pol.rego"));
        assert!(
            scan(
                &cwd,
                &v(&["build", "--secret", "id=npm,src=./pol.rego", "./ctx"]),
                1
            )
            .is_err()
        );
    }

    #[test]
    fn a_flags_value_is_never_read_as_a_flag() {
        let (_temp, cwd) = project();
        assert!(shape_of(&cwd, &["build", "--label", "--secret", "."]).is_empty());
        assert!(shape_of(&cwd, &["build", "--provenance", "--ssh", "."]).is_empty());
        assert!(shape_of(&cwd, &["build", "--build-arg", "SRC=./.npmrc", "."]).is_empty());
        assert!(shape_of(&cwd, &["build", "--", "--secret", "id=n,src=./.npmrc"]).is_empty());
    }

    #[test]
    fn nothing_before_the_commands_own_arguments_is_scanned() {
        let (_temp, cwd) = project();
        let args = v(&["image", "build", "--secret", "id=npm,src=./.npmrc", "."]);
        assert_eq!(scan(&cwd, &args, 2).unwrap().len(), 1);
        assert!(scan(&cwd, &args, 4).unwrap().is_empty());
    }

    #[test]
    fn dockers_own_help_names_nothing_on_this_machine() {
        let (_temp, cwd) = project();
        for help in ["--help", "-h"] {
            assert!(
                scan(
                    &cwd,
                    &v(&["build", "--secret", "id=npm,src=./gone", help]),
                    1
                )
                .unwrap()
                .is_empty(),
                "{help}"
            );
        }
    }

    #[test]
    fn a_context_typed_before_its_flags_is_still_the_context() {
        assert_eq!(positionals(&v(&["build", ".", "-t", "api"]), 1), vec![1]);
        assert_eq!(positionals(&v(&["build", "-t", "api", "."]), 1), vec![3]);
        assert_eq!(
            positionals(&v(&["build", ".", "-t", "api", "elsewhere"]), 1),
            vec![1, 4]
        );
    }

    #[test]
    fn a_flags_value_is_never_counted_as_a_positional() {
        assert!(positionals(&v(&["build", "--provenance", "./ctx"]), 1).is_empty());
        for spelling in [
            vec!["build", "-f", "Dockerfile", "."],
            vec!["build", "--file", "Dockerfile", "."],
            vec!["build", "--file=Dockerfile", "-q", "."],
            vec!["build", "-fDockerfile", "--no-cache", "."],
            vec!["build", "-f=Dockerfile", "."],
            vec!["build", "-qo", "./dist", "."],
            vec!["build", "--secret", "id=npm,src=./.npmrc", "."],
        ] {
            let args = v(&spelling);
            let words: Vec<&str> = positionals(&args, 1)
                .iter()
                .map(|i| args[*i].as_str())
                .collect();
            assert_eq!(words, vec!["."], "{spelling:?}");
        }
    }

    #[test]
    fn a_word_after_the_double_dash_is_a_positional_however_it_looks() {
        assert_eq!(positionals(&v(&["build", "--", "./ctx"]), 1), vec![2]);
        assert_eq!(
            positionals(
                &v(&["build", "-o", "./dist", "--", "./ctx", "-o", "./out"]),
                1
            ),
            vec![4, 5, 6]
        );
    }

    #[test]
    fn a_stdin_context_is_a_positional_like_any_other() {
        assert_eq!(positionals(&v(&["build", "-"]), 1), vec![1]);
        assert_eq!(
            positionals(&v(&["image", "build", "-t", "api", "."]), 2),
            vec![4]
        );
    }

    #[test]
    fn a_flag_that_arrives_without_its_value_is_reported() {
        let (_temp, cwd) = project();
        let err = scan(&cwd, &v(&["build", "--secret"]), 1).unwrap_err();
        assert!(err.to_string().contains("--secret"), "{err}");
    }

    #[test]
    fn the_flag_table_agrees_with_the_client_about_the_fifteen_it_does_not_print() {
        for flag in [
            "--cpu-period",
            "--cpu-quota",
            "--cpu-shares",
            "--cpuset-cpus",
            "--cpuset-mems",
            "--isolation",
            "--memory",
            "--memory-swap",
            "--print",
            "--security-opt",
        ] {
            assert!(VALUE_FLAGS.contains(&flag), "{flag} takes a value");
        }
        for flag in ["--compress", "--force-rm", "--rm", "--squash", "--help"] {
            assert!(!VALUE_FLAGS.contains(&flag), "{flag} takes none");
        }
        assert_eq!(VALUE_SHORTS, ['c', 'f', 'm', 'o', 't']);
        assert_eq!(BOOL_SHORTS, ['D', 'q', 'h']);
        for ch in VALUE_SHORTS {
            assert!(!BOOL_SHORTS.contains(ch), "-{ch} is on both sides");
        }
        for carrier in CARRIERS {
            assert!(VALUE_FLAGS.contains(&carrier.long), "{}", carrier.long);
            if let Some(ch) = carrier.short {
                assert!(VALUE_SHORTS.contains(&ch), "-{ch}");
            }
        }
    }

    #[test]
    fn a_compatibility_no_op_eats_its_value_like_any_other_flag() {
        let (_temp, cwd) = project();
        for spelling in [
            vec!["build", "-m", "512m", "."],
            vec!["build", "--memory", "512m", "."],
        ] {
            let args = v(&spelling);
            let words: Vec<&str> = positionals(&args, 1)
                .iter()
                .map(|i| args[*i].as_str())
                .collect();
            assert_eq!(words, vec!["."], "{spelling:?}");
            assert!(scan(&cwd, &args, 1).unwrap().is_empty(), "{spelling:?}");
        }
        assert!(shape_of(&cwd, &["build", "-m", "--secret", "."]).is_empty());
        for spelling in [
            vec!["build", "-m512m", "."],
            vec!["build", "-m=512m", "."],
            vec!["build", "-qm512m", "."],
            vec!["build", "-c512", "."],
        ] {
            let args = v(&spelling);
            let words: Vec<&str> = positionals(&args, 1)
                .iter()
                .map(|i| args[*i].as_str())
                .collect();
            assert_eq!(words, vec!["."], "{spelling:?}");
        }
    }

    #[test]
    fn the_dockerfile_flag_is_found_in_every_spelling_pflag_accepts() {
        for spelling in [
            vec!["build", "-f", "sub/Dockerfile", "."],
            vec!["build", "-fsub/Dockerfile", "."],
            vec!["build", "-f=sub/Dockerfile", "."],
            vec!["build", "--file", "sub/Dockerfile", "."],
            vec!["build", "--file=sub/Dockerfile", "."],
            vec!["build", "-qfsub/Dockerfile", "."],
            vec!["build", "-qf", "sub/Dockerfile", "."],
            vec!["build", "-f", "other", "-f", "sub/Dockerfile", "."],
        ] {
            let args = v(&spelling);
            let found = dockerfile(&args, 1).unwrap_or_else(|| panic!("{spelling:?} names one"));
            let (index, span) = found
                .at
                .unwrap_or_else(|| panic!("{spelling:?} has a value"));
            assert_eq!(&args[index][span], "sub/Dockerfile", "{spelling:?}");
        }

        for spelling in [
            vec!["build", "--label", "-f", "."],
            vec!["build", "--", "-f", "sub/Dockerfile", "."],
            vec!["build", "-tfoo", "."],
            vec!["build", "--filename", "x", "."],
        ] {
            assert!(dockerfile(&v(&spelling), 1).is_none(), "{spelling:?}");
        }

        let bare = dockerfile(&v(&["build", ".", "-f"]), 1).unwrap();
        assert_eq!(bare.flag, "-f");
        assert!(bare.at.is_none());
    }

    #[test]
    fn only_a_real_help_flag_stops_the_scan() {
        let (_temp, cwd) = project();
        for asking in [
            vec!["build", "--help", "."],
            vec!["build", "--help=true", "."],
            vec!["build", "-h", "."],
            vec!["build", "-qh", "."],
        ] {
            assert!(help_wanted(&v(&asking), 1), "{asking:?}");
        }
        for building in [
            vec!["build", "--build-arg", "--help", "."],
            vec!["build", "--label", "-h", "."],
            vec!["build", "--help=false", "."],
            vec!["build", "--", "--help"],
            vec!["build", "-fh", "."],
        ] {
            assert!(!help_wanted(&v(&building), 1), "{building:?}");
        }

        let args = v(&[
            "build",
            "--build-arg",
            "--help",
            "--secret",
            "id=npm,src=./.npmrc",
            ".",
        ]);
        assert_eq!(
            scan(&cwd, &args, 1).unwrap().len(),
            1,
            "the secret beside a help-shaped value is still a local path"
        );
    }

    const SMALL: Grammar = Grammar {
        values: &[("--file", Some('f')), ("--run", None)],
        switches: &[("--debug", Some('D')), ("--print", None)],
    };

    fn small(args: &[&str]) -> (Vec<String>, Words) {
        let argv = v(args);
        let words = read(&argv, 2, &SMALL);
        (argv, words)
    }

    #[test]
    fn a_commands_own_grammar_finds_its_values_in_every_pflag_spelling() {
        for (args, value) in [
            (vec!["policy", "eval", "-f", "x", "src"], "x"),
            (vec!["policy", "eval", "-fx", "src"], "x"),
            (vec!["policy", "eval", "-f=x", "src"], "x"),
            (vec!["policy", "eval", "-Df", "x", "src"], "x"),
            (vec!["policy", "eval", "-Dfx", "src"], "x"),
            (vec!["policy", "eval", "--file", "x", "src"], "x"),
            (vec!["policy", "eval", "--file=x", "src"], "x"),
        ] {
            let (argv, words) = small(&args);
            let flag = words.last(&["--file"]).unwrap();
            let (i, span) = flag.value.clone().unwrap();
            assert_eq!(&argv[i][span], value, "{args:?}");
            let typed = if args[2].starts_with("--") {
                "--file"
            } else {
                "-f"
            };
            assert_eq!(
                flag.typed, typed,
                "the value is never part of the flag quoted"
            );
            assert_eq!(words.positionals.len(), 1, "{args:?}");
            assert_eq!(argv[words.positionals[0]], "src", "{args:?}");
        }
    }

    #[test]
    fn a_value_is_not_a_positional_and_nothing_after_dashes_is_a_flag() {
        let (_, words) = small(&["policy", "test", "--run", "allow", "tests"]);
        assert_eq!(words.positionals, vec![4]);
        let (_, words) = small(&["policy", "test", "--", "-f", "x"]);
        assert_eq!(words.positionals, vec![3, 4]);
        assert!(words.flags.is_empty());
        let (_, words) = small(&["policy", "eval", "-"]);
        assert_eq!(words.positionals, vec![2]);
    }

    #[test]
    fn a_switch_is_on_only_as_pflag_leaves_it() {
        for (args, on) in [
            (vec!["p", "e", "--print"], true),
            (vec!["p", "e", "--print=true"], true),
            (vec!["p", "e", "--print=1"], true),
            (vec!["p", "e", "--print=false"], false),
            (vec!["p", "e", "--print", "--print=0"], false),
            (vec!["p", "e"], false),
        ] {
            let (argv, words) = small(&args);
            assert_eq!(words.on(&argv, "--print"), on, "{args:?}");
        }
    }
}
