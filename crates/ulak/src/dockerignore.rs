//! `.dockerignore` in docker's dialect (moby's patternmatcher), deliberately not git's.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildContext {
    pub root: PathBuf,
    #[serde(default)]
    pub dockerfile: Option<PathBuf>,
}

impl BuildContext {
    // Docker prefers `<Dockerfile>.dockerignore` beside the Dockerfile over the context's.
    pub fn ignore_file(&self) -> Option<PathBuf> {
        if let Some(df) = &self.dockerfile {
            let beside = sibling_ignore(df);
            if beside.is_file() {
                return Some(beside);
            }
        }
        let at_root = self.root.join(".dockerignore");
        at_root.is_file().then_some(at_root)
    }
}

pub fn sibling_ignore(dockerfile: &Path) -> PathBuf {
    let mut s = dockerfile.as_os_str().to_os_string();
    s.push(".dockerignore");
    PathBuf::from(s)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Keep,
    // `descend`: docker still walks a dropped directory a `!` pattern or pinned path reaches.
    Drop { descend: bool },
}

// Built from paths harvested before `drop_contained` collapses entries into `Why::Build`.
#[derive(Debug, Default)]
pub struct BuildFilter {
    contexts: Vec<Governed>,
    pinned: Vec<PathBuf>,
}

#[derive(Debug)]
struct Governed {
    root: PathBuf,
    patterns: Patterns,
}

impl BuildFilter {
    pub fn new(contexts: &[BuildContext], pinned: &[PathBuf]) -> BuildFilter {
        let mut governed: Vec<Governed> = Vec::new();
        let mut pinned: Vec<PathBuf> = pinned.to_vec();
        for ctx in contexts {
            let file = ctx.ignore_file();
            // Docker always tars the Dockerfile and ignore file; the server build reads them.
            if let Some(f) = &file {
                pinned.push(f.clone());
            }
            if let Some(df) = &ctx.dockerfile {
                pinned.push(df.clone());
            }
            // A context without an ignore file still votes to keep all of it, even nested.
            let source = file
                .clone()
                .unwrap_or_else(|| ctx.root.join(".dockerignore"));
            if governed
                .iter()
                .any(|g| g.root == ctx.root && g.patterns.source == source)
            {
                continue;
            }
            let text = file
                .map(|f| std::fs::read_to_string(f).unwrap_or_default())
                .unwrap_or_default();
            let patterns = Patterns::parse(&text, source);
            governed.push(Governed {
                root: ctx.root.clone(),
                patterns,
            });
        }
        pinned.sort();
        pinned.dedup();
        BuildFilter {
            contexts: governed,
            pinned,
        }
    }

    // Nested contexts may disagree; the looser wins so the build that reads a file has it.
    pub fn verdict(&self, abs: &Path, is_dir: bool) -> Verdict {
        if self.contexts.is_empty() {
            return Verdict::Keep;
        }
        if self.pinned.iter().any(|p| abs.starts_with(p)) {
            return Verdict::Keep;
        }
        let mut governed = false;
        let mut reachable = false;
        for ctx in &self.contexts {
            let Ok(rel) = abs.strip_prefix(&ctx.root) else {
                continue;
            };
            let rel = rel.to_string_lossy();
            if rel.is_empty() {
                return Verdict::Keep;
            }
            governed = true;
            if !ctx.patterns.matches(&rel) {
                return Verdict::Keep;
            }
            if is_dir && ctx.patterns.may_reach_into(&rel) {
                reachable = true;
            }
        }
        if !governed {
            return Verdict::Keep;
        }
        // A dropped directory holding a pinned path is still walked, or the mount arrives empty.
        let holds_pinned = is_dir && self.pinned.iter().any(|p| p.starts_with(abs));
        Verdict::Drop {
            descend: is_dir && (reachable || holds_pinned),
        }
    }
}

#[derive(Debug)]
pub struct Patterns {
    rules: Vec<Rule>,
    has_negation: bool,
    source: PathBuf,
}

#[derive(Debug)]
struct Rule {
    negated: bool,
    // Docker's prune rule compares the cleaned text literally.
    text: String,
    tokens: Vec<Tok>,
}

#[derive(Debug, PartialEq)]
enum Tok {
    Lit(char),
    AnyOne,
    Star,
    Tail,
    Segments,
    Class {
        negated: bool,
        items: Vec<ClassItem>,
    },
}

#[derive(Debug, PartialEq)]
enum ClassItem {
    One(char),
    Range(char, char),
}

impl Patterns {
    pub fn parse(text: &str, source: PathBuf) -> Patterns {
        let mut rules = Vec::new();
        let mut has_negation = false;
        for raw in text.lines() {
            // Docker tests `#` on the raw line, before trimming: "  # x" is a pattern.
            let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
            if raw.starts_with('#') {
                continue;
            }
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            let (negated, body) = match line.strip_prefix('!') {
                Some(rest) => (true, rest.trim()),
                None => (false, line),
            };
            if body.is_empty() {
                // Docker fails the build on a bare `!`; skipping it only ever sends more.
                continue;
            }
            let text = clean(body);
            let text = if text.len() > 1 {
                text.trim_start_matches('/').to_string()
            } else {
                text
            };
            if text == "." {
                continue;
            }
            has_negation |= negated;
            rules.push(Rule {
                negated,
                tokens: tokenize(&text),
                text,
            });
        }
        Patterns {
            rules,
            has_negation,
            source,
        }
    }

    // moby's `MatchesOrParentMatches`: excluded when the path or any parent matches.
    pub fn matches(&self, rel: &str) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let parents = parent_prefixes(rel);
        let mut matched = false;
        for rule in &self.rules {
            if rule.negated != matched {
                continue;
            }
            let hit = rule.matches_path(rel) || parents.iter().any(|p| rule.matches_path(p));
            if hit {
                matched = !rule.negated;
            }
        }
        matched
    }

    // Docker's lossy prune rule, copied on purpose: only a `!` pattern's literal text rescues.
    pub fn may_reach_into(&self, rel_dir: &str) -> bool {
        if !self.has_negation {
            return false;
        }
        let dir_slash = format!("{rel_dir}/");
        self.rules
            .iter()
            .filter(|r| r.negated)
            .any(|r| format!("{}/", r.text).starts_with(&dir_slash))
    }
}

impl Rule {
    fn matches_path(&self, path: &str) -> bool {
        let p: Vec<char> = path.chars().collect();
        let width = p.len() + 1;
        let mut seen = vec![false; (self.tokens.len() + 1) * width];
        walk_tokens(&self.tokens, 0, &p, 0, &mut seen, width)
    }
}

// Unlike moby's regexp, `+ ( ) |` stay literal: matching fewer paths only sends more.
// The visited table bounds backtracking; a revisited (token, position) can only fail.
fn walk_tokens(
    toks: &[Tok],
    ti: usize,
    p: &[char],
    pi: usize,
    seen: &mut Vec<bool>,
    width: usize,
) -> bool {
    let key = ti * width + pi;
    if seen[key] {
        return false;
    }
    seen[key] = true;
    let Some(tok) = toks.get(ti) else {
        return pi == p.len();
    };
    match tok {
        Tok::Lit(c) => p.get(pi) == Some(c) && walk_tokens(toks, ti + 1, p, pi + 1, seen, width),
        Tok::AnyOne => {
            p.get(pi).is_some_and(|c| *c != '/')
                && walk_tokens(toks, ti + 1, p, pi + 1, seen, width)
        }
        Tok::Class { negated, items } => {
            p.get(pi)
                .is_some_and(|c| *c != '/' && (items.iter().any(|i| i.contains(*c)) != *negated))
                && walk_tokens(toks, ti + 1, p, pi + 1, seen, width)
        }
        Tok::Star => {
            let mut j = pi;
            loop {
                if walk_tokens(toks, ti + 1, p, j, seen, width) {
                    return true;
                }
                match p.get(j) {
                    Some('/') | None => return false,
                    Some(_) => j += 1,
                }
            }
        }
        Tok::Tail => {
            let mut j = pi;
            loop {
                if walk_tokens(toks, ti + 1, p, j, seen, width) {
                    return true;
                }
                if j >= p.len() {
                    return false;
                }
                j += 1;
            }
        }
        Tok::Segments => {
            if walk_tokens(toks, ti + 1, p, pi, seen, width) {
                return true;
            }
            for (j, c) in p.iter().enumerate().skip(pi) {
                if *c == '/' && walk_tokens(toks, ti + 1, p, j + 1, seen, width) {
                    return true;
                }
            }
            false
        }
    }
}

impl ClassItem {
    fn contains(&self, c: char) -> bool {
        match self {
            ClassItem::One(x) => *x == c,
            ClassItem::Range(lo, hi) => *lo <= c && c <= *hi,
        }
    }
}

fn tokenize(pattern: &str) -> Vec<Tok> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' if chars.get(i + 1) == Some(&'*') => {
                i += 2;
                // "Treat **/ as **" — docker eats the separator.
                if chars.get(i) == Some(&'/') {
                    i += 1;
                }
                toks.push(if i >= chars.len() {
                    Tok::Tail
                } else {
                    Tok::Segments
                });
            }
            '*' => {
                toks.push(Tok::Star);
                i += 1;
            }
            '?' => {
                toks.push(Tok::AnyOne);
                i += 1;
            }
            '\\' if i + 1 < chars.len() => {
                toks.push(Tok::Lit(chars[i + 1]));
                i += 2;
            }
            '[' => match parse_class(&chars, &mut i) {
                Some(tok) => toks.push(tok),
                // Unterminated: docker rejects the file; a literal `[` sends more.
                None => {
                    toks.push(Tok::Lit('['));
                    i += 1;
                }
            },
            c => {
                toks.push(Tok::Lit(c));
                i += 1;
            }
        }
    }
    toks
}

fn parse_class(chars: &[char], i: &mut usize) -> Option<Tok> {
    let mut j = *i + 1;
    let negated = chars.get(j) == Some(&'^');
    if negated {
        j += 1;
    }
    let mut items = Vec::new();
    while let Some(&c) = chars.get(j) {
        if c == ']' {
            *i = j + 1;
            return Some(Tok::Class { negated, items });
        }
        let lo = if c == '\\' && j + 1 < chars.len() {
            j += 1;
            chars[j]
        } else {
            c
        };
        if chars.get(j + 1) == Some(&'-') && chars.get(j + 2).is_some_and(|c| *c != ']') {
            let mut k = j + 2;
            let hi = if chars[k] == '\\' && k + 1 < chars.len() {
                k += 1;
                chars[k]
            } else {
                chars[k]
            };
            items.push(ClassItem::Range(lo, hi));
            j = k + 1;
        } else {
            items.push(ClassItem::One(lo));
            j += 1;
        }
    }
    None
}

// Go's `filepath.Clean`, which docker runs on every pattern.
fn clean(p: &str) -> String {
    let rooted = p.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => match out.last() {
                Some(&"..") | None if !rooted => out.push(".."),
                Some(&"..") | None => {}
                Some(_) => {
                    out.pop();
                }
            },
            s => out.push(s),
        }
    }
    let joined = out.join("/");
    if rooted {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

fn parent_prefixes(rel: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut cut = 0;
    while let Some(next) = rel[cut..].find('/') {
        cut += next;
        if cut > 0 {
            out.push(&rel[..cut]);
        }
        cut += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pats(lines: &str) -> Patterns {
        Patterns::parse(lines, PathBuf::from("/x/.dockerignore"))
    }

    #[test]
    fn star_then_negation_is_a_whitelist_not_an_empty_tree() {
        let p = pats("*\n!stack\n!vendor-mock-stubs\n");
        assert!(p.matches("junk.zip"));
        assert!(p.matches("app-core-be-vendor"));
        assert!(p.matches("app-core-be-vendor/src/App.java"));
        assert!(!p.matches("stack"));
        assert!(!p.matches("stack/compose.yaml"));
        assert!(!p.matches("vendor-mock-stubs/stub.json"));
    }

    #[test]
    fn a_negation_reaches_inside_an_excluded_directory() {
        let p = pats("*\n!sub/keep.txt\n");
        assert!(p.matches("sub"));
        assert!(!p.matches("sub/keep.txt"));
        assert!(p.matches("sub/other.txt"));
        assert!(p.may_reach_into("sub"));
        assert!(!p.may_reach_into("other"));
    }

    #[test]
    fn a_double_star_negation_does_not_unprune_a_directory() {
        let p = pats("*\n!**/keep.txt\n");
        assert!(!p.may_reach_into("sub"));
    }

    #[test]
    fn stars_respect_separators_and_double_stars_do_not() {
        let p = pats("a/*.log\n");
        assert!(p.matches("a/x.log"));
        assert!(!p.matches("a/b/x.log"), "* must not cross a slash");

        let p = pats("**/target\n");
        assert!(p.matches("target"));
        assert!(p.matches("a/target"));
        assert!(p.matches("a/b/target"));
        assert!(!p.matches("a/targets"));

        let p = pats("logs/**\n");
        assert!(p.matches("logs/a"));
        assert!(p.matches("logs/a/b"));
        assert!(!p.matches("logs"), "`logs/**` is the contents, not the dir");

        let p = pats("a/**/b\n");
        assert!(p.matches("a/b"), "** may stand for no segment at all");
        assert!(p.matches("a/x/b"));
        assert!(p.matches("a/x/y/b"));
    }

    #[test]
    fn question_marks_and_character_classes() {
        let p = pats("tmp?\n");
        assert!(p.matches("tmp1"));
        assert!(!p.matches("tmp"));
        assert!(!p.matches("tmp/x"), "? must not match a separator");

        let p = pats("*.[oa]\n");
        assert!(p.matches("lib.o"));
        assert!(p.matches("lib.a"));
        assert!(!p.matches("lib.c"));

        let p = pats("v[0-9]\n");
        assert!(p.matches("v7"));
        assert!(!p.matches("va"));

        let p = pats("[^x]y\n");
        assert!(p.matches("ay"));
        assert!(!p.matches("xy"));
    }

    #[test]
    fn a_dot_is_a_dot_and_a_backslash_escapes() {
        let p = pats("a.txt\n");
        assert!(p.matches("a.txt"));
        assert!(!p.matches("axtxt"));

        let p = pats("we\\*ird\n");
        assert!(p.matches("we*ird"));
        assert!(!p.matches("weXird"));
    }

    #[test]
    fn regexp_metacharacters_are_literals_not_quantifiers() {
        let p = pats("a+b\n");
        assert!(p.matches("a+b"));
        assert!(!p.matches("aab"));
    }

    #[test]
    fn comments_blank_lines_and_path_spelling() {
        let p = pats("# a comment\n\n  \n/build/\n./dist\nsrc//gen\n");
        assert!(p.matches("build"));
        assert!(p.matches("build/out.js"));
        assert!(p.matches("dist"));
        assert!(p.matches("src/gen"));
        let p = pats("  #notacomment\n");
        assert!(p.matches("#notacomment"));
    }

    #[test]
    fn the_last_pattern_with_a_say_wins() {
        let p = pats("docs\n!docs/api\ndocs/api/internal\n");
        assert!(p.matches("docs/readme.md"));
        assert!(!p.matches("docs/api/v1.md"));
        assert!(p.matches("docs/api/internal/secret.md"));
    }

    #[test]
    fn cleaning_matches_go() {
        assert_eq!(clean("./a/b/"), "a/b");
        assert_eq!(clean("a//b"), "a/b");
        assert_eq!(clean("a/../b"), "b");
        assert_eq!(clean("/a"), "/a");
        assert_eq!(clean(""), ".");
        assert_eq!(clean("."), ".");
        assert_eq!(parent_prefixes("a/b/c"), vec!["a", "a/b"]);
        assert!(parent_prefixes("a").is_empty());
    }

    #[test]
    fn a_pattern_full_of_stars_still_answers_quickly() {
        let p = pats("*a*a*a*a*a*a*a*a*a*a*b\n");
        assert!(!p.matches(&"a".repeat(64)));
    }

    fn ctx(root: &str) -> BuildContext {
        BuildContext {
            root: PathBuf::from(root),
            dockerfile: None,
        }
    }

    fn write(dir: &Path, rel: &str, body: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    #[test]
    fn a_path_under_no_build_context_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "ctx/.dockerignore", "*\n");
        let f = BuildFilter::new(&[ctx(&root.join("ctx").to_string_lossy())], &[]);
        assert_eq!(f.verdict(&root.join("elsewhere/x"), false), Verdict::Keep);
        assert!(matches!(
            f.verdict(&root.join("ctx/x"), false),
            Verdict::Drop { .. }
        ));
    }

    #[test]
    fn a_mounted_path_overrides_the_ignore_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, ".dockerignore", "*\n!stack\n");
        write(root, "app-core-be/listeners.yml", "x");
        write(root, "app-core-be/src/App.java", "x");
        let mount = root.join("app-core-be/listeners.yml");
        let f = BuildFilter::new(
            &[ctx(&root.to_string_lossy())],
            std::slice::from_ref(&mount),
        );

        assert_eq!(f.verdict(&mount, false), Verdict::Keep);
        assert!(
            matches!(
                f.verdict(&root.join("app-core-be/src/App.java"), false),
                Verdict::Drop { .. }
            ),
            "the rest of that repo has no reason to travel"
        );
        assert_eq!(
            f.verdict(&root.join("app-core-be"), true),
            Verdict::Drop { descend: true }
        );
        assert_eq!(
            f.verdict(&root.join("build-junk"), true),
            Verdict::Drop { descend: false }
        );
    }

    #[test]
    fn the_ignore_file_and_the_dockerfile_always_travel() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, ".dockerignore", "*\n");
        write(root, "Dockerfile", "FROM scratch\n");
        let f = BuildFilter::new(
            &[BuildContext {
                root: root.to_path_buf(),
                dockerfile: Some(root.join("Dockerfile")),
            }],
            &[],
        );
        assert_eq!(f.verdict(&root.join(".dockerignore"), false), Verdict::Keep);
        assert_eq!(f.verdict(&root.join("Dockerfile"), false), Verdict::Keep);
    }

    #[test]
    fn a_dockerfile_ignore_file_wins_over_the_context_one() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, ".dockerignore", "*\n");
        write(root, "Dockerfile.web", "FROM scratch\n");
        write(root, "Dockerfile.web.dockerignore", "only-this\n");
        let c = BuildContext {
            root: root.to_path_buf(),
            dockerfile: Some(root.join("Dockerfile.web")),
        };
        assert_eq!(
            c.ignore_file(),
            Some(root.join("Dockerfile.web.dockerignore"))
        );
        let f = BuildFilter::new(&[c], &[]);
        assert!(matches!(
            f.verdict(&root.join("only-this"), false),
            Verdict::Drop { .. }
        ));
        assert_eq!(f.verdict(&root.join("anything-else"), false), Verdict::Keep);
    }

    #[test]
    fn when_nested_contexts_disagree_the_looser_one_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, ".dockerignore", "svc\n");
        write(root, "svc/.dockerignore", "junk\n");
        let f = BuildFilter::new(
            &[
                ctx(&root.to_string_lossy()),
                ctx(&root.join("svc").to_string_lossy()),
            ],
            &[],
        );
        assert_eq!(f.verdict(&root.join("svc/app.js"), false), Verdict::Keep);
        assert!(matches!(
            f.verdict(&root.join("svc/junk"), false),
            Verdict::Drop { .. }
        ));
    }

    #[test]
    fn a_nested_context_without_an_ignore_file_keeps_what_the_outer_one_drops() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, ".dockerignore", "libs\nscratch\n");
        write(root, "libs/util.rs", "x");
        let f = BuildFilter::new(
            &[
                ctx(&root.to_string_lossy()),
                ctx(&root.join("libs").to_string_lossy()),
            ],
            &[],
        );
        assert_eq!(f.verdict(&root.join("libs"), true), Verdict::Keep);
        assert_eq!(f.verdict(&root.join("libs/util.rs"), false), Verdict::Keep);
        assert!(
            matches!(f.verdict(&root.join("scratch"), true), Verdict::Drop { .. }),
            "outside the inner context the outer file still decides"
        );
    }

    #[test]
    fn a_context_without_an_ignore_file_narrows_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let f = BuildFilter::new(&[ctx(&root.to_string_lossy())], &[]);
        assert_eq!(f.verdict(&root.join("anything"), false), Verdict::Keep);
        assert_eq!(f.verdict(&root.join("deep/thing"), true), Verdict::Keep);
    }
}
