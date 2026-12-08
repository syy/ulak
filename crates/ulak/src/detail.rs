//! The detail screen's state, and what keys do on it.
//!
//! One thing's own page: a container's logs, inspect and stats, a
//! stack's merged logs, an image's, volume's or network's inspect, or
//! the service's log. `app.rs` routes input here once a detail screen
//! is up (`App::on_detail_key`) and `panes.rs` draws what this keeps.
//! Pure, like `app.rs`: lines arrive as `feed::Msg`s and leave as
//! `Effect`s.
//!
//! - **A reader's place is kept.** Lines are merged in by Docker's
//!   timestamp as they arrive (`LogView::push`), and once the reader has
//!   scrolled up, a line landing below what they see does not move their
//!   text; only `f` or scrolling to the bottom follows again.
//! - **What is shown is what can be shared.** A container's inspect
//!   opens as a summary with variables' values hidden (`summary_lines`);
//!   `v` swaps in the raw document for whoever asks.

use std::collections::VecDeque;
use std::time::Instant;

use ratatui::crossterm::event::{KeyCode, KeyEvent};

use crate::app::{App, Effect, Screen, contains};
use crate::dialog::{Input, Overlay, Prompt};
use crate::engine;
use crate::verbs;

/// Log lines kept per view; older ones are dropped and counted.
pub const LOG_CAP: usize = 20_000;

#[derive(Debug, Clone)]
pub struct Source {
    pub name: String,
    pub id: String,
    pub ended: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LogLine {
    pub source: usize,
    pub stamp: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct LogView {
    pub stream: u64,
    pub sources: Vec<Source>,
    pub lines: VecDeque<LogLine>,
    pub dropped: u64,
    pub follow: bool,
    /// Logical lines between the newest line and the bottom of the view.
    pub scroll: usize,
    pub wrap: bool,
    pub timestamps: bool,
    pub search: Option<String>,
    /// The line the last search jump landed on, drawn marked.
    pub hit: Option<usize>,
    /// Rows the view last drew, so a jump can show a match mid-screen.
    pub page: std::cell::Cell<usize>,
}

impl LogView {
    pub(crate) fn new(stream: u64, sources: Vec<Source>) -> LogView {
        LogView {
            stream,
            sources,
            lines: VecDeque::new(),
            dropped: 0,
            follow: true,
            scroll: 0,
            wrap: false,
            timestamps: false,
            search: None,
            hit: None,
            page: std::cell::Cell::new(0),
        }
    }

    /// Lines arrive per container and per pipe: stdout and stderr are read
    /// apart, so even one container's backlog lands as two bursts. Each
    /// line is merged in by Docker's fixed-width stamp, scanning back only
    /// as far as it must.
    pub(crate) fn push(&mut self, source: usize, raw: &str) {
        let (stamp, text) = engine::split_timestamp(raw);
        let line = LogLine {
            source,
            stamp: stamp.map(str::to_string),
            text: text.to_string(),
        };
        let at = match &line.stamp {
            Some(stamp) => {
                let mut at = self.lines.len();
                let floor = at.saturating_sub(2_000);
                while at > floor {
                    match &self.lines[at - 1].stamp {
                        Some(prev) if prev > stamp => at -= 1,
                        _ => break,
                    }
                }
                at
            }
            _ => self.lines.len(),
        };
        self.lines.insert(at, line);
        if let Some(hit) = self.hit.as_mut()
            && at <= *hit
        {
            *hit += 1;
        }
        if !self.follow && at >= self.lines.len() - 1 - self.scroll.min(self.lines.len() - 1) {
            // Keep a reader's place: a line landing below what they see
            // must not scroll the text out from under them.
            self.scroll += 1;
        }
        if self.lines.len() > LOG_CAP {
            self.lines.pop_front();
            self.dropped += 1;
            self.hit = self.hit.and_then(|h| h.checked_sub(1));
        }
    }

    pub(crate) fn scroll_by(&mut self, delta: isize) {
        let max = self.lines.len().saturating_sub(1);
        let next = (self.scroll as isize + delta).clamp(0, max as isize) as usize;
        self.scroll = next;
        self.follow = next == 0;
    }

    /// Jump to the next match older or newer than the last one — or,
    /// before any, than the bottom line — and show it mid-screen.
    pub(crate) fn jump(&mut self, older: bool) -> bool {
        let Some(term) = self.search.as_ref().map(|s| s.to_lowercase()) else {
            return false;
        };
        let len = self.lines.len();
        if len == 0 {
            return false;
        }
        let bottom = len - 1 - self.scroll.min(len - 1);
        let matches = |i: &usize| contains(&self.lines[*i].text, &term);
        let found = if older {
            (0..self.hit.unwrap_or(bottom + 1)).rev().find(matches)
        } else {
            (self.hit.unwrap_or(bottom) + 1..len).find(matches)
        };
        match found {
            Some(i) => {
                self.hit = Some(i);
                self.scroll = (len - 1 - i).saturating_sub(self.page.get() / 2);
                self.follow = self.scroll == 0;
                true
            }
            None => false,
        }
    }
}

impl LogView {
    /// Which match the marked line is, oldest first, and how many lines
    /// match the search; `None` without a search.
    pub fn tally(&self) -> Option<(Option<usize>, usize)> {
        let term = self.search.as_ref()?.to_lowercase();
        let mut nth = None;
        let mut total = 0;
        for (i, line) in self.lines.iter().enumerate() {
            if contains(&line.text, &term) {
                total += 1;
                if self.hit == Some(i) {
                    nth = Some(total);
                }
            }
        }
        Some((nth, total))
    }
}

/// How a `TextView`'s lines read, and so how the view colours them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Format {
    /// `docker inspect`, pretty-printed.
    #[default]
    Json,
    /// A container's ports, mounts and variables: `summary_lines`.
    Summary,
    /// The service's log, as it wrote it.
    Log,
}

/// A scrollable text: an inspect document, or the service's log.
#[derive(Debug, Clone, Default)]
pub struct TextView {
    pub req: u64,
    pub lines: Vec<String>,
    pub format: Format,
    /// The other reading of the same document — the raw JSON behind a
    /// summary, or the summary behind the JSON — which `v` swaps in.
    pub other: Vec<String>,
    pub scroll: usize,
    pub loading: bool,
    pub error: Option<String>,
    pub search: Option<String>,
    /// Rows the view last drew, so a log can open on its newest lines.
    pub page: std::cell::Cell<usize>,
}

impl TextView {
    /// `v`: the summary and the raw JSON trade places.
    fn swap(&mut self) -> bool {
        let format = match self.format {
            Format::Summary => Format::Json,
            Format::Json if !self.other.is_empty() => Format::Summary,
            _ => return false,
        };
        std::mem::swap(&mut self.lines, &mut self.other);
        self.format = format;
        self.scroll = 0;
        self.search = None;
        true
    }

    /// The document as it arrived, read the way its subject asks.
    pub(crate) fn land(&mut self, subject: &Subject, text: &str) {
        self.scroll = 0;
        self.other.clear();
        self.format = Format::Json;
        match subject {
            Subject::ServiceLog => {
                self.format = Format::Log;
                self.lines = text.lines().map(str::to_string).collect();
                // Newest last, and that is what anyone opens it for.
                let page = self.page.get().max(1);
                self.scroll = self.lines.len().saturating_sub(page);
            }
            Subject::Container(_) => {
                let raw: Vec<String> = pretty(text).lines().map(str::to_string).collect();
                match engine::parse_inspected(text) {
                    Some(summary) => {
                        self.lines = summary_lines(&summary);
                        self.other = raw;
                        self.format = Format::Summary;
                    }
                    None if text.trim_start().starts_with(['[', '{']) => {
                        self.lines = vec![
                            "summary unavailable for this inspect output — press v for raw JSON"
                                .to_string(),
                        ];
                        self.other = raw;
                        self.format = Format::Summary;
                    }
                    None => self.lines = raw,
                }
            }
            _ => self.lines = pretty(text).lines().map(str::to_string).collect(),
        }
    }

    pub(crate) fn jump(&mut self, forward: bool) -> bool {
        let Some(term) = self.search.as_ref().map(|s| s.to_lowercase()) else {
            return false;
        };
        let hit = |i: &usize| self.lines[*i].to_lowercase().contains(&term);
        let found = if forward {
            (self.scroll + 1..self.lines.len()).find(hit)
        } else {
            (0..self.scroll).rev().find(hit)
        };
        match found {
            Some(i) => {
                self.scroll = i;
                true
            }
            None => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Logs,
    Inspect,
    Stats,
}

/// What a detail screen is about.
#[derive(Debug, Clone, PartialEq)]
pub enum Subject {
    Container(String),
    Stack(String),
    Image(String),
    Volume(String),
    Network(String),
    /// The background service's log on this machine: `L` on the Ulak tab.
    ServiceLog,
}

impl Subject {
    /// Docker's object type, for `docker inspect --type`.
    fn kind(&self) -> Option<&'static str> {
        match self {
            Subject::Container(_) => Some("container"),
            Subject::Image(_) => Some("image"),
            Subject::Volume(_) => Some("volume"),
            Subject::Network(_) => Some("network"),
            Subject::Stack(_) | Subject::ServiceLog => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Detail {
    pub subject: Subject,
    pub title: String,
    pub pane: Pane,
    pub logs: Option<LogView>,
    pub inspect: TextView,
}

impl Detail {
    pub fn panes(&self) -> &'static [Pane] {
        match self.subject {
            Subject::Container(_) => &[Pane::Logs, Pane::Inspect, Pane::Stats],
            Subject::Stack(_) => &[Pane::Logs],
            Subject::Image(_) | Subject::Volume(_) | Subject::Network(_) | Subject::ServiceLog => {
                &[Pane::Inspect]
            }
        }
    }
}

impl App {
    pub(crate) fn logs_mut(&mut self, stream: u64) -> Option<&mut LogView> {
        match &mut self.screen {
            Screen::Detail(d) => d.logs.as_mut().filter(|l| l.stream == stream),
            Screen::Main => None,
        }
    }

    pub(crate) fn open(&mut self, subject: Subject, title: String, pane: Pane) -> Vec<Effect> {
        let mut fx = self.close_detail_fx();
        let mut detail = Detail {
            subject,
            title,
            pane,
            logs: None,
            inspect: TextView::default(),
        };
        fx.extend(self.load_pane(&mut detail));
        self.screen = Screen::Detail(Box::new(detail));
        fx
    }

    /// Start whatever the pane shows, if it has not started yet.
    fn load_pane(&mut self, detail: &mut Detail) -> Vec<Effect> {
        match (detail.pane, &detail.subject) {
            (Pane::Logs, Subject::Container(id)) if detail.logs.is_none() => {
                let stream = self.id();
                let name = self
                    .container_by_id(id)
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| id.clone());
                detail.logs = Some(LogView::new(
                    stream,
                    vec![Source {
                        name,
                        id: id.clone(),
                        ended: None,
                    }],
                ));
                vec![Effect::OpenLogs {
                    stream,
                    ids: vec![id.clone()],
                }]
            }
            (Pane::Inspect, Subject::ServiceLog)
                if !detail.inspect.loading && detail.inspect.lines.is_empty() =>
            {
                let req = self.id();
                detail.inspect.req = req;
                detail.inspect.loading = true;
                detail.inspect.error = None;
                vec![Effect::ServiceLog { req }]
            }
            (Pane::Inspect, subject)
                if !detail.inspect.loading && detail.inspect.lines.is_empty() =>
            {
                let (
                    Some(kind),
                    Subject::Container(id)
                    | Subject::Image(id)
                    | Subject::Volume(id)
                    | Subject::Network(id),
                ) = (subject.kind(), subject)
                else {
                    return Vec::new();
                };
                match verbs::inspect_argv(kind, id) {
                    Ok(argv) => {
                        let req = self.id();
                        detail.inspect.req = req;
                        detail.inspect.loading = true;
                        detail.inspect.error = None;
                        vec![Effect::Fetch { req, argv }]
                    }
                    Err(e) => {
                        detail.inspect.error = Some(crate::ui::flatten(&e));
                        Vec::new()
                    }
                }
            }
            _ => Vec::new(),
        }
    }

    pub(crate) fn close_detail_fx(&mut self) -> Vec<Effect> {
        match &self.screen {
            Screen::Detail(d) => match &d.logs {
                Some(logs) => vec![Effect::CloseLogs {
                    stream: logs.stream,
                }],
                None => Vec::new(),
            },
            Screen::Main => Vec::new(),
        }
    }

    pub(crate) fn back(&mut self) -> Vec<Effect> {
        let fx = self.close_detail_fx();
        self.screen = Screen::Main;
        fx
    }

    pub(crate) fn on_detail_key(&mut self, key: KeyEvent, now: Instant) -> Vec<Effect> {
        let Screen::Detail(detail) = &self.screen else {
            return Vec::new();
        };
        let panes = detail.panes();
        let pane = detail.pane;
        let subject = detail.subject.clone();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Backspace => return self.back(),
            KeyCode::Tab | KeyCode::Right | KeyCode::BackTab | KeyCode::Left if panes.len() > 1 => {
                let at = panes.iter().position(|p| *p == pane).unwrap_or(0) as isize;
                let step = if matches!(key.code, KeyCode::Tab | KeyCode::Right) {
                    1
                } else {
                    -1
                };
                let next = panes[(at + step).rem_euclid(panes.len() as isize) as usize];
                return self.show_pane(next);
            }
            KeyCode::Char(c @ '1'..='3') => {
                if let Some(next) = panes.get(c as usize - '1' as usize).copied() {
                    return self.show_pane(next);
                }
                return Vec::new();
            }
            KeyCode::Char('/') if pane != Pane::Stats => {
                self.overlay = Overlay::Input(Input {
                    prompt: Prompt::Search,
                    text: String::new(),
                    before: String::new(),
                });
                return Vec::new();
            }
            _ => {}
        }
        if let Some(fx) = self.on_pane_key(pane, key) {
            return fx;
        }
        // The subject's own verbs, as on the list.
        match subject {
            Subject::Container(id) => match self.container_by_id(&id).cloned() {
                Some(c) => self.container_verb(&c, key, now),
                None => Vec::new(),
            },
            // Read it again: the service keeps writing.
            Subject::ServiceLog if key.code == KeyCode::Char('L') => {
                self.open(Subject::ServiceLog, "service log".into(), Pane::Inspect)
            }
            Subject::Image(_)
            | Subject::Volume(_)
            | Subject::Network(_)
            | Subject::Stack(_)
            | Subject::ServiceLog => Vec::new(),
        }
    }

    pub(crate) fn show_pane(&mut self, next: Pane) -> Vec<Effect> {
        let Screen::Detail(detail) = &mut self.screen else {
            return Vec::new();
        };
        let mut detail = std::mem::replace(
            detail,
            Box::new(Detail {
                subject: Subject::Stack(String::new()),
                title: String::new(),
                pane: Pane::Logs,
                logs: None,
                inspect: TextView::default(),
            }),
        );
        detail.pane = next;
        let fx = self.load_pane(&mut detail);
        self.screen = Screen::Detail(detail);
        fx
    }

    /// Scrolling and toggles inside a pane; `None` when the key is not
    /// the pane's, so the subject's verbs get a turn.
    fn on_pane_key(&mut self, pane: Pane, key: KeyEvent) -> Option<Vec<Effect>> {
        let Screen::Detail(detail) = &mut self.screen else {
            return None;
        };
        let page = 20isize;
        match pane {
            Pane::Logs => {
                let logs = detail.logs.as_mut()?;
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') => logs.scroll_by(1),
                    KeyCode::Down | KeyCode::Char('j') => logs.scroll_by(-1),
                    KeyCode::PageUp => logs.scroll_by(page),
                    KeyCode::PageDown => logs.scroll_by(-page),
                    KeyCode::Home | KeyCode::Char('g') => logs.scroll_by(isize::MAX / 2),
                    KeyCode::End | KeyCode::Char('G') => logs.scroll_by(isize::MIN / 2),
                    KeyCode::Char('f') => {
                        logs.follow = !logs.follow;
                        if logs.follow {
                            logs.scroll = 0;
                        }
                    }
                    KeyCode::Char('w') => logs.wrap = !logs.wrap,
                    KeyCode::Char('t') => logs.timestamps = !logs.timestamps,
                    KeyCode::Char('n') => {
                        logs.jump(true);
                    }
                    KeyCode::Char('N') => {
                        logs.jump(false);
                    }
                    KeyCode::Char('c') => {
                        logs.lines.clear();
                        logs.scroll = 0;
                        logs.follow = true;
                        logs.hit = None;
                    }
                    _ => return None,
                }
                Some(Vec::new())
            }
            Pane::Inspect => {
                let text = &mut detail.inspect;
                let max = text.lines.len().saturating_sub(1);
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') => text.scroll = text.scroll.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => text.scroll = (text.scroll + 1).min(max),
                    KeyCode::PageUp => text.scroll = text.scroll.saturating_sub(page as usize),
                    KeyCode::PageDown => text.scroll = (text.scroll + page as usize).min(max),
                    KeyCode::Home | KeyCode::Char('g') => text.scroll = 0,
                    KeyCode::End | KeyCode::Char('G') => text.scroll = max,
                    KeyCode::Char('n') => {
                        text.jump(true);
                    }
                    KeyCode::Char('N') => {
                        text.jump(false);
                    }
                    KeyCode::Char('v') if text.swap() => {}
                    _ => return None,
                }
                Some(Vec::new())
            }
            Pane::Stats => None,
        }
    }
}

/// Pretty-print a JSON document; anything else is shown as it came.
fn pretty(text: &str) -> String {
    serde_json::from_str::<serde_json::Value>(text)
        .ok()
        .and_then(|v| serde_json::to_string_pretty(&v).ok())
        .unwrap_or_else(|| text.to_string())
}

/// A container's inspect as a person reads it: a heading per section,
/// its entries indented under it. Variables keep their names and lose
/// their values, the rule the audit trail keeps (`audit::hide_value`):
/// a summary is what ends up on a shared screen, and `v` shows the raw
/// document, values and all, to whoever asks for it.
pub fn summary_lines(s: &engine::Inspected) -> Vec<String> {
    let none = || "  none".to_string();
    let mut out = vec!["Ports".to_string()];
    if s.ports.is_empty() {
        out.push(none());
    }
    for (port, hosts) in &s.ports {
        out.push(if hosts.is_empty() {
            format!("  {port}  not published")
        } else {
            format!("  {} → {port}", hosts.join(", "))
        });
    }
    out.push(String::new());
    out.push("Mounts".to_string());
    if s.mounts.is_empty() {
        out.push(none());
    }
    for m in &s.mounts {
        let from = match m.kind.as_str() {
            "volume" if !m.name.is_empty() => m.name.as_str(),
            "tmpfs" => "tmpfs",
            _ => m.source.as_str(),
        };
        let mode = if m.rw { "" } else { "  read-only" };
        out.push(format!("  {:<6} {from} → {}{mode}", m.kind, m.destination));
    }
    out.push(String::new());
    out.push("Environment  values hidden — v shows docker inspect".to_string());
    if s.env.is_empty() {
        out.push(none());
    }
    for pair in &s.env {
        out.push(format!("  {}", crate::audit::hide_value(pair, true)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{INSPECT, app, code, key, ran};
    use crate::app::{Row, Tab};
    use crate::feed::Msg;

    #[test]
    fn enter_opens_logs_and_esc_closes_the_stream() {
        let mut a = app();
        a.on_key(code(KeyCode::Down), Instant::now());
        let fx = a.on_key(code(KeyCode::Enter), Instant::now());
        let [Effect::OpenLogs { stream, ids }] = fx.as_slice() else {
            panic!("{fx:?}");
        };
        let stream = *stream;
        assert_eq!(ids.len(), 1);
        a.on_msg(
            Msg::Lines {
                stream,
                source: 0,
                lines: vec!["2026-10-12T21:08:44.039917653Z ready".into()],
            },
            Instant::now(),
        );
        let Screen::Detail(d) = &a.screen else {
            panic!("expected the container page");
        };
        let logs = d.logs.as_ref().unwrap();
        assert_eq!(logs.lines[0].text, "ready");
        assert_eq!(
            logs.lines[0].stamp.as_deref(),
            Some("2026-10-12T21:08:44.039917653Z")
        );
        let fx = a.on_key(code(KeyCode::Esc), Instant::now());
        assert_eq!(fx, vec![Effect::CloseLogs { stream }]);
        assert!(matches!(a.screen, Screen::Main));
    }

    #[test]
    fn a_stack_view_merges_its_containers_lines_by_time() {
        let mut view = LogView::new(
            1,
            vec![
                Source {
                    name: "web".into(),
                    id: "a".into(),
                    ended: None,
                },
                Source {
                    name: "db".into(),
                    id: "b".into(),
                    ended: None,
                },
            ],
        );
        view.push(0, "2026-10-12T21:00:02.000000000Z web two");
        view.push(1, "2026-10-12T21:00:01.000000000Z db one");
        view.push(1, "2026-10-12T21:00:03.000000000Z db three");
        let texts: Vec<&str> = view.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, vec!["db one", "web two", "db three"]);
    }

    #[test]
    fn one_containers_stderr_backlog_lands_between_its_stdout_lines() {
        let mut view = LogView::new(
            1,
            vec![Source {
                name: "worker".into(),
                id: "a".into(),
                ended: None,
            }],
        );
        // The stdout reader drains its burst before the stderr reader runs.
        view.push(0, "2026-10-12T21:00:01.000000000Z tick 1");
        view.push(0, "2026-10-12T21:00:03.000000000Z tick 2");
        view.push(0, "2026-10-12T21:00:05.000000000Z tick 3");
        view.push(0, "2026-10-12T21:00:04.000000000Z ERROR job 2");
        let texts: Vec<&str> = view.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, vec!["tick 1", "tick 2", "ERROR job 2", "tick 3"]);
    }

    #[test]
    fn scrolling_up_stops_following_and_new_lines_keep_the_readers_place() {
        let mut view = LogView::new(
            1,
            vec![Source {
                name: "web".into(),
                id: "a".into(),
                ended: None,
            }],
        );
        for i in 0..10 {
            view.push(0, &format!("line {i}"));
        }
        view.scroll_by(3);
        assert!(!view.follow);
        view.push(0, "line 10");
        assert_eq!(view.scroll, 4, "the reader's line stays put");
        view.scroll_by(isize::MIN / 2);
        assert!(view.follow && view.scroll == 0);
    }

    #[test]
    fn the_log_cap_drops_the_oldest_and_counts_them() {
        let mut view = LogView::new(
            1,
            vec![Source {
                name: "web".into(),
                id: "a".into(),
                ended: None,
            }],
        );
        for i in 0..LOG_CAP + 5 {
            view.push(0, &format!("{i}"));
        }
        assert_eq!(view.lines.len(), LOG_CAP);
        assert_eq!(view.dropped, 5);
        assert_eq!(view.lines[0].text, "5");
    }

    #[test]
    fn search_jumps_to_older_matches_first() {
        let mut view = LogView::new(
            1,
            vec![Source {
                name: "web".into(),
                id: "a".into(),
                ended: None,
            }],
        );
        for text in ["boot", "ERROR one", "ok", "error two", "ok"] {
            view.push(0, text);
        }
        view.search = Some("error".into());
        assert!(view.jump(true));
        assert_eq!(view.scroll, 1, "error two is one above the bottom");
        assert!(view.jump(true));
        assert_eq!(view.scroll, 3);
        assert!(!view.jump(true), "nothing older");
        assert!(view.jump(false));
        assert_eq!(view.scroll, 1);
        // With a page drawn, the match lands mid-screen, and the next
        // jump starts from the match, not from the bottom.
        view.page.set(4);
        view.hit = None;
        view.scroll = 0;
        assert!(view.jump(true));
        assert_eq!(
            (view.hit, view.scroll),
            (Some(3), 0),
            "too near the bottom to centre"
        );
        assert!(view.jump(true));
        assert_eq!((view.hit, view.scroll), (Some(1), 1));
        // A line arriving keeps the mark on the same text.
        view.push(0, "later");
        assert_eq!(view.lines[view.hit.unwrap()].text, "ERROR one");
    }

    #[test]
    fn l_on_the_ulak_tab_opens_the_services_log_at_its_newest_lines() {
        let mut a = app();
        let now = Instant::now();
        assert!(
            a.on_key(key('L'), now).is_empty(),
            "L belongs to the Ulak tab"
        );
        assert!(matches!(a.screen, Screen::Main));
        a.on_key(key('5'), now);
        let fx = a.on_key(key('L'), now);
        let [Effect::ServiceLog { req }] = fx[..] else {
            panic!("{fx:?}");
        };
        let Screen::Detail(d) = &a.screen else {
            panic!("no detail screen");
        };
        assert_eq!(d.subject, Subject::ServiceLog);
        assert_eq!(d.panes(), &[Pane::Inspect]);
        assert!(d.inspect.loading);
        d.inspect.page.set(4);
        let log: String = (1..=10).map(|i| format!("line {i}\n")).collect();
        a.on_msg(
            Msg::Fetched {
                req,
                result: Ok(log),
            },
            now,
        );
        let Screen::Detail(d) = &a.screen else {
            panic!("no detail screen");
        };
        assert_eq!(d.inspect.format, Format::Log);
        assert_eq!(d.inspect.lines.len(), 10);
        assert_eq!(
            d.inspect.scroll, 6,
            "the last page shows, newest line at the bottom"
        );
        // The service keeps writing: L reads it again.
        let fx = a.on_key(key('L'), now);
        let [Effect::ServiceLog { req }] = fx[..] else {
            panic!("{fx:?}");
        };
        a.on_msg(
            Msg::Fetched {
                req,
                result: Err("the background service has not written a log".into()),
            },
            now,
        );
        let Screen::Detail(d) = &a.screen else {
            panic!("no detail screen");
        };
        assert!(
            d.inspect
                .error
                .as_deref()
                .is_some_and(|e| e.contains("not written"))
        );
        a.on_key(code(KeyCode::Esc), now);
        assert!(matches!(a.screen, Screen::Main));
        assert_eq!(a.tab, Tab::Project);
    }

    #[test]
    fn a_containers_inspect_opens_as_a_summary_with_values_hidden_and_v_shows_the_json() {
        let mut a = app();
        let now = Instant::now();
        a.select(1);
        let Some(Row::Container(i)) = a.selected() else {
            panic!("{:?}", a.selected());
        };
        let id = a.containers[i].id.clone();
        let fx = a.on_key(key('i'), now);
        let [Effect::Fetch { req, .. }] = fx[..] else {
            panic!("{fx:?}");
        };
        a.on_msg(
            Msg::Fetched {
                req,
                result: Ok(INSPECT.into()),
            },
            now,
        );
        let Screen::Detail(d) = &a.screen else {
            panic!("no detail screen");
        };
        assert_eq!(d.subject, Subject::Container(id));
        assert_eq!(d.inspect.format, Format::Summary);
        assert_eq!(
            d.inspect.lines,
            [
                "Ports",
                "  127.0.0.1:8000 → 80/tcp",
                "  443/tcp  not published",
                "  18080 → 8080/tcp",
                "",
                "Mounts",
                "  bind   /srv/conf → /etc/app  read-only",
                "  volume pgdata → /var/lib/postgresql/data",
                "",
                "Environment  values hidden — v shows docker inspect",
                "  DB_PASSWORD=***",
                "  EMPTY=***",
                "  PATH=***",
            ]
        );
        a.on_key(code(KeyCode::Down), now);
        a.on_key(key('v'), now);
        let Screen::Detail(d) = &a.screen else {
            panic!("no detail screen");
        };
        assert_eq!(d.inspect.format, Format::Json);
        assert_eq!(d.inspect.scroll, 0, "the other reading starts at its top");
        assert!(d.inspect.lines.iter().any(|l| l.contains("hunter2")));
        assert_eq!(d.inspect.lines[0], "[");
        a.on_key(key('v'), now);
        let Screen::Detail(d) = &a.screen else {
            panic!("no detail screen");
        };
        assert_eq!(d.inspect.format, Format::Summary);
        // The container's own verbs still answer on its page.
        assert_eq!(ran(&a.on_key(key('r'), now)), ["restart demo-db-1"]);
    }

    #[test]
    fn an_inspect_that_is_not_one_containers_stays_raw_and_v_does_nothing() {
        let mut view = TextView::default();
        view.land(&Subject::Image("sha".into()), INSPECT);
        assert_eq!(view.format, Format::Json);
        assert!(!view.swap(), "an image has no summary to swap in");
        let mut view = TextView::default();
        view.land(&Subject::Container("x".into()), "Error: No such container");
        assert_eq!(view.format, Format::Json);
        assert_eq!(view.lines, ["Error: No such container"]);
        assert!(!view.swap());

        // Unparseable JSON fails closed to a placeholder so env values stay hidden until `v`.
        let mut view = TextView::default();
        view.land(
            &Subject::Container("x".into()),
            r#"{"Config":{"Env":["SECRET=topsecret"]}}"#,
        );
        assert_eq!(view.format, Format::Summary);
        assert!(view.lines.iter().all(|l| !l.contains("topsecret")));
        assert!(view.swap());
        assert_eq!(view.format, Format::Json);
        assert!(view.lines.iter().any(|l| l.contains("topsecret")));
    }

    #[test]
    fn inspect_text_is_pretty_printed() {
        assert_eq!(pretty("[{\"a\":1}]"), "[\n  {\n    \"a\": 1\n  }\n]");
        assert_eq!(pretty("not json"), "not json");
    }
}
