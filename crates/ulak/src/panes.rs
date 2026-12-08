//! Drawing a detail screen: its bar and its logs, inspect and stats panes.
//!
//! `detail.rs` keeps what these show. A log that colours itself keeps
//! its colours (`ansi.rs`); a plain one gets its level words marked
//! (`levels`), and search matches are marked on top of either. A line
//! is wrapped or cut on cells, never on bytes. Charts' axes read in
//! round numbers (`nice_ceiling`, `nice_bytes`).

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Axis, Block, BorderType, Chart, Clear, Dataset, GraphType, Paragraph};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, Hits};
use crate::cells::{fit, short_name, short_status, wrap, wrap_words};
use crate::detail::{Detail, Format, LogView, Pane, Subject};
use crate::theme::{ACCENT, BAD, BUSY, GOOD, SOURCES, bold, dim, dot, scrollbar};

pub(crate) fn detail_bar(f: &mut Frame, area: Rect, app: &App, d: &Detail, hits: &mut Hits) {
    let container = match &d.subject {
        Subject::Container(id) => Some(app.container_by_id(id)),
        _ => None,
    };
    let title = match container {
        Some(Some(c)) if !c.project.is_empty() => format!("{} · {}", short_name(c), c.project),
        _ => d.title.clone(),
    };
    hits.keys.push((
        Rect::new(area.x, area.y, (title.width() + 3) as u16, 1),
        "esc".into(),
    ));
    let mut spans = vec![
        Span::styled(" ← ", Style::new().fg(ACCENT)),
        Span::styled(title, bold()),
        Span::raw("   "),
    ];
    // The panes come right after the name, so a narrow window keeps them.
    let mut x = area.x + spans.iter().map(|s| s.width()).sum::<usize>() as u16;
    if d.panes().len() > 1 {
        for (i, pane) in d.panes().iter().enumerate() {
            let label = format!(" {} {} ", i + 1, pane_title(*pane));
            let w = label.width() as u16;
            hits.panes.push((Rect::new(x, area.y, w, 1), *pane));
            let style = if *pane == d.pane {
                Style::new()
                    .fg(Color::Black)
                    .bg(ACCENT)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(Color::Gray)
            };
            spans.push(Span::styled(label, style));
            spans.push(Span::raw(" "));
            x += w + 1;
        }
        spans.push(Span::raw("  "));
    }
    match container {
        Some(Some(c)) => {
            spans.push(dot(c.tone()));
            spans.push(Span::styled(short_status(&c.status), dim()));
            let home = app.ports_home(&c.project, &c.service);
            if let Some(p) = home.first() {
                spans.push(Span::styled(
                    format!("  localhost:{p}"),
                    Style::new().fg(ACCENT),
                ));
            }
            if home.len() > 1 {
                spans.push(Span::styled(format!(" +{}", home.len() - 1), dim()));
            }
        }
        Some(None) => spans.push(Span::styled("gone — it was removed", Style::new().fg(BAD))),
        None => {}
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn pane_title(pane: Pane) -> &'static str {
    match pane {
        Pane::Logs => "Logs",
        Pane::Inspect => "Inspect",
        Pane::Stats => "Stats",
    }
}

pub(crate) fn detail_body(f: &mut Frame, area: Rect, app: &App, d: &Detail) {
    match d.pane {
        Pane::Logs => {
            if let Some(logs) = &d.logs {
                logs_pane(f, area, logs);
            }
        }
        Pane::Inspect => inspect_pane(f, area, d),
        Pane::Stats => stats_pane(f, area, app, d),
    }
}

fn logs_pane(f: &mut Frame, area: Rect, logs: &LogView) {
    let width = area.width.saturating_sub(1) as usize;
    let height = area.height as usize;
    if width == 0 || height == 0 {
        return;
    }
    let total = logs.lines.len();
    logs.page.set(height);
    let ended: Vec<&crate::detail::Source> =
        logs.sources.iter().filter(|s| s.ended.is_some()).collect();
    if total == 0 {
        let text = if ended.len() == logs.sources.len() && !ended.is_empty() {
            format!(
                "  no output · {}",
                ended[0].ended.clone().unwrap_or_default()
            )
        } else {
            "  waiting for output…".to_string()
        };
        f.render_widget(Paragraph::new(Line::styled(text, dim())), area);
        return;
    }
    let name_w = if logs.sources.len() > 1 {
        logs.sources
            .iter()
            .map(|s| s.name.width())
            .max()
            .unwrap_or(0)
            .min(16)
    } else {
        0
    };
    let bottom = total - logs.scroll.min(total.saturating_sub(1));
    let mut rows: Vec<Line> = Vec::new();
    let mut i = bottom;
    while i > 0 && rows.len() < height {
        i -= 1;
        let mut line = log_line(logs, &logs.lines[i], name_w);
        if logs.hit == Some(i) {
            line = line.patch_style(Style::new().bg(Color::Indexed(237)));
        }
        let mut pieces = if logs.wrap {
            wrap(line, width)
        } else {
            vec![line]
        };
        while let Some(piece) = pieces.pop() {
            if rows.len() >= height {
                break;
            }
            rows.push(piece);
        }
    }
    rows.reverse();
    let mut lines = rows;
    let missing = height.saturating_sub(lines.len());
    if missing > 0 && i == 0 {
        // The top of the buffer: say what came before it, if anything.
        if logs.dropped > 0 {
            lines.insert(
                0,
                Line::styled(format!("  … {} older line(s) dropped", logs.dropped), dim()),
            );
        }
    }
    f.render_widget(Paragraph::new(lines), area);
    scrollbar(f, area, total, bottom.saturating_sub(height.min(bottom)));
    // Where the stream stands, in the corner, when it is not just live.
    let mut flags: Vec<Span> = Vec::new();
    if let (Some(term), Some((nth, total))) = (&logs.search, logs.tally()) {
        let at = match nth {
            Some(n) => format!("{n} of {total}"),
            None if total == 0 => "no match".into(),
            None => format!("{total} match(es)"),
        };
        flags.push(Span::styled(
            format!(" /{term}  {at} "),
            Style::new().fg(Color::Black).bg(ACCENT),
        ));
    }
    if !logs.follow {
        flags.push(Span::styled(
            format!(" paused · {} newer ", logs.scroll),
            Style::new().fg(Color::Black).bg(BUSY),
        ));
    }
    for s in &ended {
        flags.push(Span::styled(
            format!(
                " {} ended: {} ",
                s.name,
                s.ended.clone().unwrap_or_default()
            ),
            Style::new().fg(Color::Black).bg(Color::Gray),
        ));
    }
    if !flags.is_empty() {
        let w: usize = flags.iter().map(|s| s.width()).sum();
        let w = (w as u16).min(area.width);
        let r = Rect::new(area.right().saturating_sub(w + 1), area.y, w, 1);
        f.render_widget(Clear, r);
        f.render_widget(Paragraph::new(Line::from(flags)), r);
    }
}

fn log_line(logs: &LogView, line: &crate::detail::LogLine, name_w: usize) -> Line<'static> {
    let mut spans = Vec::new();
    if name_w > 0 {
        let src = logs.sources.get(line.source);
        let name = src.map(|s| s.name.as_str()).unwrap_or("?");
        spans.push(Span::styled(
            format!("{} │ ", fit(name, name_w)),
            Style::new().fg(SOURCES[line.source % SOURCES.len()]),
        ));
    }
    if logs.timestamps
        && let Some(stamp) = &line.stamp
    {
        // `2026-10-12T21:08:44.039917653Z` → `10-12 21:08:44.039`
        let short = stamp
            .get(5..23)
            .map(|s| s.replace('T', " "))
            .unwrap_or_else(|| stamp.clone());
        spans.push(Span::styled(format!("{short} "), dim()));
    }
    let mut body = crate::ansi::styled(&line.text);
    // A log that colours itself knows best; a plain one gets its level
    // word marked, the one thing a reader scans a wall of text for.
    if body.iter().all(|s| s.style == Style::default()) {
        body = levels(body);
    }
    match &logs.search {
        Some(term) if !term.is_empty() => spans.extend(highlight(body, term)),
        _ => spans.extend(body),
    }
    Line::from(spans)
}

/// Colour the level words of a plain log line: ERROR and its kin red,
/// WARN yellow. Whole words only, so `terror` stays plain.
fn levels(spans: Vec<Span<'static>>) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for span in spans {
        let text = span.content.to_string();
        let mut at = 0;
        let mut start = 0;
        let bytes = text.as_bytes();
        while at < bytes.len() {
            if !bytes[at].is_ascii_alphabetic() {
                at += 1;
                continue;
            }
            let end = bytes[at..]
                .iter()
                .position(|b| !b.is_ascii_alphabetic())
                .map_or(bytes.len(), |n| at + n);
            let word = &text[at..end];
            let style = match word.to_ascii_lowercase().as_str() {
                "error" | "err" | "fatal" | "panic" | "critical" | "crit" | "emerg" | "alert" => {
                    Some(Style::new().fg(BAD).add_modifier(Modifier::BOLD))
                }
                "warn" | "warning" => Some(Style::new().fg(BUSY).add_modifier(Modifier::BOLD)),
                _ => None,
            };
            if let Some(style) = style {
                if at > start {
                    out.push(Span::styled(text[start..at].to_string(), span.style));
                }
                out.push(Span::styled(word.to_string(), style));
                start = end;
            }
            at = end;
        }
        if start < text.len() {
            out.push(Span::styled(text[start..].to_string(), span.style));
        }
    }
    out
}

/// Mark every case-insensitive occurrence of `term`, keeping the styles
/// the log itself asked for everywhere else.
fn highlight(spans: Vec<Span<'static>>, term: &str) -> Vec<Span<'static>> {
    let mark = Style::new().fg(Color::Black).bg(Color::Yellow);
    let needle = term.to_lowercase();
    let mut out = Vec::new();
    for span in spans {
        let text = span.content.to_string();
        let lower = text.to_lowercase();
        // Lowercasing can change byte lengths outside ASCII; only then
        // fall back to leaving the span as it is.
        if lower.len() != text.len() {
            out.push(span);
            continue;
        }
        let mut at = 0;
        while let Some(found) = lower[at..].find(&needle) {
            let start = at + found;
            let end = start + needle.len();
            if start > at {
                out.push(Span::styled(text[at..start].to_string(), span.style));
            }
            out.push(Span::styled(
                text[start..end].to_string(),
                span.style.patch(mark),
            ));
            at = end;
        }
        if at < text.len() {
            out.push(Span::styled(text[at..].to_string(), span.style));
        }
    }
    out
}

fn inspect_pane(f: &mut Frame, area: Rect, d: &Detail) {
    let text = &d.inspect;
    text.page.set(area.height as usize);
    if text.loading {
        f.render_widget(
            Paragraph::new(Line::styled("  reading…", Style::new().fg(BUSY))),
            area,
        );
        return;
    }
    if let Some(err) = &text.error {
        let what = if d.subject == Subject::ServiceLog {
            "  cannot show the service log"
        } else {
            "  docker inspect failed"
        };
        // Wrapped: the step that fixes it comes last.
        let mut lines = vec![Line::styled(what, Style::new().fg(BAD))];
        lines.extend(
            wrap_words(err, (area.width as usize).saturating_sub(4).max(20))
                .into_iter()
                .map(|l| Line::raw(format!("  {l}"))),
        );
        f.render_widget(Paragraph::new(lines), area);
        return;
    }
    if text.lines.is_empty() && text.format == Format::Log {
        f.render_widget(
            Paragraph::new(Line::styled(
                "  the service has not written anything yet",
                dim(),
            )),
            area,
        );
        return;
    }
    let term = text.search.as_ref().map(|s| s.to_lowercase());
    let lines: Vec<Line> = text
        .lines
        .iter()
        .skip(text.scroll)
        .take(area.height as usize)
        .map(|l| {
            let line = match text.format {
                Format::Json => json_line(l),
                Format::Summary => summary_line(l),
                Format::Log => Line::from(levels(vec![Span::raw(l.clone())])),
            };
            match &term {
                Some(t) if l.to_lowercase().contains(t.as_str()) => {
                    Line::from(highlight(line.spans, t))
                }
                _ => line,
            }
        })
        .collect();
    f.render_widget(Paragraph::new(lines), area);
    scrollbar(
        f,
        area,
        text.lines.len() + area.height as usize - 1,
        text.scroll,
    );
}

/// One line of a container's summary (`app::summary_lines`): a section's
/// heading, or an entry under it, whose hidden values are dimmed.
fn summary_line(line: &str) -> Line<'static> {
    if !line.starts_with(' ') {
        return match line.split_once("  ") {
            Some((title, note)) => Line::from(vec![
                Span::styled(
                    title.to_string(),
                    Style::new().fg(ACCENT).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("  {note}"), dim()),
            ]),
            None => Line::styled(
                line.to_string(),
                Style::new().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
        };
    }
    match line.strip_suffix("***") {
        Some(name) => Line::from(vec![
            Span::raw(name.to_string()),
            Span::styled("***", dim()),
        ]),
        None => Line::raw(line.to_string()),
    }
}

/// Colour one line of pretty-printed JSON: keys, strings, numbers and
/// literals each get their own colour.
pub fn json_line(line: &str) -> Line<'static> {
    let indent = line.len() - line.trim_start().len();
    let rest = line.trim_start();
    let mut spans = vec![Span::raw(line[..indent].to_string())];
    let value = if rest.starts_with('"')
        && let Some(end) = closing_quote(rest)
        && rest[end + 1..].starts_with(':')
    {
        spans.push(Span::styled(
            rest[..=end].to_string(),
            Style::new().fg(ACCENT),
        ));
        spans.push(Span::styled(":".to_string(), dim()));
        &rest[end + 2..]
    } else {
        rest
    };
    let trimmed = value.trim_start();
    if value.len() > trimmed.len() {
        spans.push(Span::raw(value[..value.len() - trimmed.len()].to_string()));
    }
    let (body, tail) = match trimmed.strip_suffix(',') {
        Some(b) => (b, ","),
        None => (trimmed, ""),
    };
    let style = if body.starts_with('"') {
        Style::new().fg(GOOD)
    } else if matches!(body, "true" | "false" | "null") {
        Style::new().fg(BUSY)
    } else if body.parse::<f64>().is_ok() {
        Style::new().fg(Color::Magenta)
    } else {
        dim()
    };
    spans.push(Span::styled(body.to_string(), style));
    if !tail.is_empty() {
        spans.push(Span::styled(tail.to_string(), dim()));
    }
    Line::from(spans)
}

/// Index of the quote closing the string that opens `s`.
fn closing_quote(s: &str) -> Option<usize> {
    let mut escaped = false;
    for (i, ch) in s.char_indices().skip(1) {
        match ch {
            '\\' if !escaped => escaped = true,
            '"' if !escaped => return Some(i),
            _ => escaped = false,
        }
    }
    None
}

fn stats_pane(f: &mut Frame, area: Rect, app: &App, d: &Detail) {
    let Subject::Container(id) = &d.subject else {
        return;
    };
    let Some(c) = app.container_by_id(id) else {
        f.render_widget(
            Paragraph::new(Line::styled("  the container is gone", dim())),
            area,
        );
        return;
    };
    let Some(h) = app.history(c).filter(|_| c.running()) else {
        let why = if c.running() {
            if app.stats_up {
                "  waiting for the first sample…"
            } else {
                "  live stats are paused — retrying"
            }
        } else {
            "  not running, so there is nothing to measure"
        };
        f.render_widget(Paragraph::new(Line::styled(why, dim())), area);
        return;
    };
    let [charts, numbers] =
        Layout::vertical([Constraint::Fill(1), Constraint::Length(2)]).areas(area);
    // Side by side when there is room for two readable charts.
    let [cpu_area, mem_area] = if charts.width >= 110 {
        Layout::horizontal([Constraint::Fill(1), Constraint::Fill(1)]).areas(charts)
    } else {
        Layout::vertical([Constraint::Fill(1), Constraint::Fill(1)]).areas(charts)
    };
    let cpu_peak = h.cpu.iter().copied().fold(0.0f64, f64::max);
    let cpu_top = nice_ceiling(cpu_peak.max(1.0));
    chart(
        f,
        cpu_area,
        format!(" CPU {:.1}%  · peak {:.1}% ", h.last.cpu, cpu_peak),
        &h.cpu,
        cpu_top,
        ACCENT,
        |v| {
            if cpu_top < 10.0 {
                format!("{v:.1}%")
            } else {
                format!("{v:.0}%")
            }
        },
    );
    let mem_peak = h.used.iter().copied().fold(0.0f64, f64::max);
    let mem_top = nice_bytes(mem_peak);
    let limit = h
        .last
        .mem_usage
        .split(" / ")
        .nth(1)
        .unwrap_or("")
        .to_string();
    chart(
        f,
        mem_area,
        format!(
            " Memory {}  · {:.1}% of {limit} ",
            bytes(h.last.mem_bytes),
            h.last.mem
        ),
        &h.used,
        mem_top,
        Color::Magenta,
        bytes,
    );
    let lines = vec![
        Line::from(vec![
            Span::styled(" network ", dim()),
            Span::raw(h.last.net_io.clone()),
            Span::styled("   disk ", dim()),
            Span::raw(h.last.block_io.clone()),
            Span::styled("   processes ", dim()),
            Span::raw(h.last.pids.clone()),
        ]),
        Line::styled(
            format!(
                " the last {} · one sample a second, from docker stats",
                span_of(h.cpu.len())
            ),
            dim(),
        ),
    ];
    f.render_widget(Paragraph::new(lines), numbers);
}

/// One series over the last two minutes, newest at the right edge, the
/// way Docker Desktop draws its resource graphs.
fn chart(
    f: &mut Frame,
    area: Rect,
    title: String,
    series: &std::collections::VecDeque<f64>,
    top: f64,
    color: Color,
    label: impl Fn(f64) -> String,
) {
    let n = series.len();
    let points: Vec<(f64, f64)> = series
        .iter()
        .enumerate()
        .map(|(i, v)| ((i + HISTORY_SPAN - n) as f64, *v))
        .collect();
    let datasets = vec![
        Dataset::default()
            .marker(ratatui::symbols::Marker::Braille)
            .graph_type(GraphType::Line)
            .style(Style::new().fg(color))
            .data(&points),
    ];
    let x_labels: Vec<Line> = ["-2m", "-1m", "now"]
        .into_iter()
        .map(|l| Line::styled(l, dim()))
        .collect();
    let y_labels: Vec<Line> = [0.0, top / 2.0, top]
        .into_iter()
        .map(|v| Line::styled(label(v), dim()))
        .collect();
    f.render_widget(
        Chart::new(datasets)
            .block(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .border_style(dim())
                    .title(Span::styled(title, bold())),
            )
            .x_axis(
                Axis::default()
                    .bounds([0.0, (HISTORY_SPAN - 1) as f64])
                    .labels(x_labels)
                    .style(dim()),
            )
            .y_axis(
                Axis::default()
                    .bounds([0.0, top])
                    .labels(y_labels)
                    .style(dim()),
            ),
        area,
    );
}

/// How many samples a chart's width stands for.
const HISTORY_SPAN: usize = crate::app::HISTORY;

/// The next 1, 2 or 5 times a power of ten at or above `v`, so an axis
/// reads in round numbers.
pub fn nice_ceiling(v: f64) -> f64 {
    if v <= 0.0 || !v.is_finite() {
        return 1.0;
    }
    let power = 10f64.powf(v.log10().floor());
    for step in [1.0, 2.0, 5.0, 10.0] {
        if step * power >= v * (1.0 - 1e-9) {
            return step * power;
        }
    }
    10.0 * power
}

/// The power of two at or above `v`, from 1 MiB: a memory axis reads
/// 256 MiB, 512 MiB, 1 GiB — the steps memory is sized in.
pub fn nice_bytes(v: f64) -> f64 {
    let mut top = 1024.0 * 1024.0;
    while top < v && top < 1e18 {
        top *= 2.0;
    }
    top
}

/// Bytes in binary units, short: `688 KiB`, `4.5 MiB`, `1.2 GiB`.
pub fn bytes(b: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b.max(0.0);
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 || v >= 100.0 {
        format!("{v:.0} {}", UNITS[unit])
    } else {
        format!("{v:.1} {}", UNITS[unit])
    }
}

/// `45 s`, `2 min`: how long a run of one-second samples covers.
fn span_of(samples: usize) -> String {
    if samples < 60 {
        format!("{samples} s")
    } else {
        format!("{} min", samples / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_logs_get_their_level_words_marked() {
        let marked = |text: &str| -> Vec<String> {
            levels(vec![Span::raw(text.to_string())])
                .into_iter()
                .filter(|s| s.style != Style::default())
                .map(|s| s.content.to_string())
                .collect()
        };
        assert_eq!(marked("2026 ERROR job failed"), vec!["ERROR"]);
        assert_eq!(marked("level=warn msg=slow"), vec!["warn"]);
        assert!(marked("terror and errors and warnings").is_empty());
        let all: String = levels(vec![Span::raw("a ERROR b".to_string())])
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(all, "a ERROR b", "no text is lost");
    }

    #[test]
    fn axes_read_in_round_numbers() {
        assert_eq!(nice_ceiling(0.3), 0.5);
        assert_eq!(nice_ceiling(1.0), 1.0);
        assert_eq!(nice_ceiling(3.2), 5.0);
        assert_eq!(nice_ceiling(120.0), 200.0);
        assert_eq!(nice_bytes(700.0 * 1024.0), 1024.0 * 1024.0);
        assert_eq!(nice_bytes(300.0 * 1024.0 * 1024.0), 512.0 * 1024.0 * 1024.0);
        assert_eq!(bytes(512.0 * 1024.0 * 1024.0), "512 MiB");
        assert_eq!(bytes(688.0 * 1024.0), "688 KiB");
        assert_eq!(bytes(4.5 * 1024.0 * 1024.0), "4.5 MiB");
        assert_eq!(bytes(12.0), "12 B");
    }

    #[test]
    fn json_lines_colour_keys_and_values_apart() {
        let line = json_line("    \"Running\": true,");
        let texts: Vec<&str> = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(texts, vec!["    ", "\"Running\"", ":", " ", "true", ","]);
        assert_eq!(line.spans[1].style.fg, Some(ACCENT));
        assert_eq!(line.spans[4].style.fg, Some(BUSY));
        let line = json_line("  \"a\\\"b\": \"x\"");
        assert_eq!(line.spans[1].content, "\"a\\\"b\"");
        assert_eq!(json_line("  }").spans.last().unwrap().content, "}");
    }

    #[test]
    fn highlight_marks_every_match_and_keeps_other_styles() {
        let spans = highlight(
            vec![Span::styled("Error: error", Style::new().fg(Color::Red))],
            "error",
        );
        let marked: Vec<&str> = spans
            .iter()
            .filter(|s| s.style.bg == Some(Color::Yellow))
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(marked, vec!["Error", "error"]);
        assert!(
            spans
                .iter()
                .all(|s| s.style.fg == Some(Color::Red) || s.style.bg == Some(Color::Yellow))
        );
    }
}
