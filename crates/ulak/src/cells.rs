//! Text fitted to terminal cells.
//!
//! Widths are counted in cells (`unicode_width`), never in bytes or
//! chars, so wide characters neither overflow a column nor leave it
//! ragged. A cut text ends in `…` and a path keeps its end
//! (`fit_tail`), the part that tells two of them apart. Docker's own
//! long forms read shorter here without losing a fact (`short_name`,
//! `short_status`, `short_ports`), and a run of samples becomes a
//! sparkline a few cells wide (`spark`).

use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::engine::Container;

pub(crate) fn width_of(spans: &[Span]) -> usize {
    spans.iter().map(Span::width).sum()
}

/// As many `words` as fit in `room` cells, joined by `sep`, leaving
/// room for the `+N` that counts the rest: `(shown, rest)`.
pub(crate) fn words_fitting(words: &[String], sep: &str, room: usize) -> (String, usize) {
    let mut shown = String::new();
    let mut count = 0;
    for (i, word) in words.iter().enumerate() {
        let rest = words.len() - i - 1;
        let more = if rest > 0 {
            sep.width() + format!("+{rest}").width()
        } else {
            0
        };
        let gap = if count > 0 { sep.width() } else { 0 };
        if shown.width() + gap + word.width() + more > room {
            break;
        }
        if count > 0 {
            shown.push_str(sep);
        }
        shown.push_str(word);
        count += 1;
    }
    (shown, words.len() - count)
}

/// Cut a line into rows of at most `width` cells, spans and all.
pub fn wrap(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    if width == 0 {
        return vec![line];
    }
    let mut rows: Vec<Line<'static>> = Vec::new();
    let mut row: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for span in line.spans {
        let mut piece = String::new();
        for ch in span.content.chars() {
            let w = ch.width().unwrap_or(0);
            if used + w > width {
                if !piece.is_empty() {
                    row.push(Span::styled(std::mem::take(&mut piece), span.style));
                }
                rows.push(Line::from(std::mem::take(&mut row)));
                used = 0;
            }
            piece.push(ch);
            used += w;
        }
        if !piece.is_empty() {
            row.push(Span::styled(piece, span.style));
        }
    }
    if !row.is_empty() || rows.is_empty() {
        rows.push(Line::from(row));
    }
    rows
}

/// Exactly `width` cells: padded, or cut with an ellipsis.
pub fn fit(s: &str, width: usize) -> String {
    let w = s.width();
    if w <= width {
        let mut out = s.to_string();
        out.push_str(&" ".repeat(width - w));
        return out;
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if used + cw > width - 1 {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push('…');
    used += 1;
    out.push_str(&" ".repeat(width.saturating_sub(used)));
    out
}

/// `s` in at most `width` columns, keeping its end: "…/project/dir".
pub fn fit_tail(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    let mut tail: Vec<char> = Vec::new();
    let mut used = 1;
    for ch in s.chars().rev() {
        let cw = ch.width().unwrap_or(0);
        if used + cw > width {
            break;
        }
        tail.push(ch);
        used += cw;
    }
    if width == 0 {
        return String::new();
    }
    let tail: String = tail.into_iter().rev().collect();
    // Start at a whole path component when there is one to start at.
    let tail = match tail.find('/') {
        Some(at) if at > 0 => &tail[at..],
        _ => &tail[..],
    };
    format!("…{tail}")
}

/// Greedy word wrap for prose: a word longer than the line is cut.
pub fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let mut rows: Vec<String> = Vec::new();
    let mut row = String::new();
    for word in text.split_whitespace() {
        let need = if row.is_empty() {
            word.width()
        } else {
            row.width() + 1 + word.width()
        };
        if need <= width {
            if !row.is_empty() {
                row.push(' ');
            }
            row.push_str(word);
            continue;
        }
        if !row.is_empty() {
            rows.push(std::mem::take(&mut row));
        }
        if word.width() <= width {
            row.push_str(word);
        } else {
            for piece in wrap(Line::raw(word.to_string()), width.max(1)) {
                rows.push(piece.spans.iter().map(|s| s.content.as_ref()).collect());
            }
            row = rows.pop().unwrap_or_default();
        }
    }
    if !row.is_empty() || rows.is_empty() {
        rows.push(row);
    }
    rows
}

/// Pad a line of spans to `width` so a selection highlight spans the row.
pub(crate) fn pad_line(mut spans: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let used: usize = spans.iter().map(|s| s.width()).sum();
    if used > width {
        let mut out = Vec::new();
        let mut left = width;
        for s in spans {
            if left == 0 {
                break;
            }
            let w = s.width();
            if w <= left {
                left -= w;
                out.push(s);
            } else {
                out.push(Span::styled(fit(&s.content, left), s.style));
                left = 0;
            }
        }
        return Line::from(out);
    }
    spans.push(Span::raw(" ".repeat(width - used)));
    Line::from(spans)
}

/// Bytes as GiB with one decimal, the way Docker Desktop shows memory.
pub fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

/// A compact age: `4s`, `3m`, `2h`, `5d`.
pub fn ago(now: u64, then: u64) -> String {
    let s = now.saturating_sub(then);
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        3600..=86399 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

pub(crate) const SPARK: &[char] = &['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// The name a container goes by inside its stack: `demo-web-1` → `web-1`.
pub fn short_name(c: &Container) -> String {
    let name = c.name.trim_start_matches('/');
    let short = if c.project.is_empty() {
        name
    } else {
        name.strip_prefix(&format!("{}-", c.project))
            .or_else(|| name.strip_prefix(&format!("{}_", c.project)))
            .unwrap_or(name)
    };
    if c.oneoff() {
        format!("{short} (run)")
    } else {
        short.to_string()
    }
}

/// `.Status` in fewer cells, keeping every fact: `Up About a minute
/// (healthy)` → `Up 1 min · healthy`, `Exited (0) 3 hours ago` →
/// `Exited (0) 3 h ago`.
pub fn short_status(status: &str) -> String {
    let mut s = status.to_string();
    for (long, short) in [
        ("Less than a second", "<1 s"),
        ("About a minute", "1 min"),
        ("About an hour", "1 h"),
        (" seconds", " s"),
        (" second", " s"),
        (" minutes", " min"),
        (" minute", " min"),
        (" hours", " h"),
        (" hour", " h"),
        (" days", " d"),
        (" day", " d"),
        (" weeks", " w"),
        (" week", " w"),
        (" months", " mo"),
        (" month", " mo"),
        (" years", " y"),
        (" year", " y"),
        (" (healthy)", " · healthy"),
        (" (unhealthy)", " · unhealthy"),
        (" (health: starting)", " · starting"),
        (" (Paused)", " · paused"),
    ] {
        s = s.replace(long, short);
    }
    s
}

/// Published ports as `docker ps` prints them, made shorter: IPv6 twins
/// dropped, `0.0.0.0:` as `*:`, `/tcp` implied. `.Ports` is a display
/// string joined with ", ", not a CSV flag value.
pub fn short_ports(raw: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for part in raw.split(", ").map(str::trim).filter(|p| !p.is_empty()) {
        if part.starts_with(":::") || part.starts_with("[::]:") {
            continue;
        }
        let p = part
            .replace("0.0.0.0:", "*:")
            .replace("->", "→")
            .replace("/tcp", "");
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out.join(" ")
}

/// Where a forwarded port lands: the service, and the server's port when
/// `[forward] remap` brought it home on another number. A port nobody
/// remapped reads exactly as it did before remaps existed.
pub(crate) fn forward_target(service: &str, remote_port: Option<u32>) -> String {
    match remote_port {
        Some(p) => format!("{service}:{p}"),
        None => service.to_string(),
    }
}

/// A sparkline in block characters, scaled to the window's own peak but
/// never below `floor`, so an idle container reads flat, not jittery.
pub fn spark(values: &[f64], floor: f64) -> String {
    let peak = values.iter().copied().fold(floor, f64::max);
    values
        .iter()
        .map(|v| {
            let level = ((v / peak) * (SPARK.len() - 1) as f64).round() as usize;
            SPARK[level.min(SPARK.len() - 1)]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::{Color, Style};

    #[test]
    fn long_paths_keep_their_end() {
        assert_eq!(fit_tail("/srv/app", 20), "/srv/app");
        assert_eq!(fit_tail("/very/long/path/to/project", 12), "…/to/project");
        assert_eq!(fit_tail("/very/long/path/to/project", 14), "…/to/project");
        assert_eq!(fit_tail("/a/b", 0), "");
        assert!(fit_tail("/x/ünïcödé/dir", 8).width() <= 8);
    }

    #[test]
    fn fit_pads_and_cuts_on_cell_width() {
        assert_eq!(fit("abc", 5), "abc  ");
        assert_eq!(fit("abcdef", 4), "abc…");
        assert_eq!(fit("日本語", 4), "日… ");
        assert_eq!(fit("x", 0), "");
    }

    #[test]
    fn wrapping_cuts_on_cells_and_keeps_styles() {
        let line = Line::from(vec![
            Span::styled("abcd", Style::new().fg(Color::Red)),
            Span::raw("efg"),
        ]);
        let rows = wrap(line, 3);
        let texts: Vec<String> = rows
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.to_string()).collect())
            .collect();
        assert_eq!(texts, vec!["abc", "def", "g"]);
        assert_eq!(rows[1].spans[0].style.fg, Some(Color::Red));
        assert_eq!(wrap(Line::raw(""), 5).len(), 1);
    }

    #[test]
    fn prose_wraps_on_words() {
        assert_eq!(
            wrap_words("Delete web? Its files are gone.", 12),
            vec!["Delete web?", "Its files", "are gone."]
        );
        assert_eq!(
            wrap_words("abcdefghij xy", 4),
            vec!["abcd", "efgh", "ij", "xy"]
        );
        assert_eq!(wrap_words("", 10), vec![""]);
    }

    #[test]
    fn ages_are_compact() {
        assert_eq!(ago(100, 96), "4s");
        assert_eq!(ago(1000, 820), "3m");
        assert_eq!(ago(10_000, 2_800), "2h");
        assert_eq!(ago(10, 20), "0s", "a clock behind the file is not negative");
    }

    #[test]
    fn short_names_and_ports_read_like_docker_desktop() {
        let c = Container {
            name: "demo-web-1".into(),
            project: "demo".into(),
            ..Container::default()
        };
        assert_eq!(short_name(&c), "web-1");
        assert_eq!(
            short_ports("0.0.0.0:8080->80/tcp, :::8080->80/tcp, 127.0.0.1:5432->5432/tcp, 443/tcp"),
            "*:8080→80 127.0.0.1:5432→5432 443"
        );
        assert_eq!(short_ports(""), "");
    }

    #[test]
    fn statuses_shrink_without_losing_a_fact() {
        assert_eq!(
            short_status("Up About a minute (healthy)"),
            "Up 1 min · healthy"
        );
        assert_eq!(
            short_status("Up 3 minutes (health: starting)"),
            "Up 3 min · starting"
        );
        assert_eq!(
            short_status("Exited (137) 2 hours ago"),
            "Exited (137) 2 h ago"
        );
        assert_eq!(short_status("Up 5 days (Paused)"), "Up 5 d · paused");
        assert_eq!(short_status("Up Less than a second"), "Up <1 s");
        assert_eq!(short_status("Created"), "Created");
    }

    #[test]
    fn the_sparkline_is_flat_when_idle_and_shaped_when_busy() {
        assert_eq!(spark(&[0.1, 0.2, 0.1], 5.0), "▁▁▁");
        assert_eq!(spark(&[0.0, 50.0, 100.0], 5.0), "▁▅█");
    }
}
