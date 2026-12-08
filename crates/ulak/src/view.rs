//! What the dashboard shows: one pure function from `App` to a frame.
//!
//! Nothing here decides anything. `draw` reads the state `app.rs` keeps
//! and returns where it put the things a mouse can hit, so a click is
//! interpreted by the same module that interprets a key. Rendering into
//! ratatui's `TestBackend` is therefore enough to test a screen, and the
//! snapshot tests at the bottom are the screens themselves.
//!
//! This file draws the frame: header, tabs, the lists, the status line
//! and the footer. A detail screen (`panes.rs`), the preview under a list
//! (`peek.rs`) and whatever floats over the screen (`popup.rs`) are
//! drawn beside it, all from one palette (`theme.rs`) and one set of
//! cell-width text rules (`cells.rs`).
//!
//! Layout, top to bottom: a header naming the project, the server and
//! the link; tabs; the body; one status line (running work, or the newest
//! notice); one line of the keys that apply to what is selected. Columns
//! that do not fit are dropped from the least useful end rather than
//! squeezed into unreadable stubs. A list that does not fit keeps its
//! first items whole and accounts for the rest: a row's ports count them
//! (`+3`) and `o` lists them all; the footer drops its last keys, never
//! `?` or `q`, because help names every key; the header's server facts
//! drop from the end too, never a warning (`header_facts`), because low
//! disk is the one there worth acting on.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, Group, History, Hits, Link, Row, Screen, Sel, TABS, Tab, TaskView};
use crate::cells::{
    ago, fit, gib, pad_line, short_name, short_ports, short_status, spark, width_of, words_fitting,
};
use crate::detail::{Format, Pane, Subject};
use crate::dialog::{Overlay, Prompt};
use crate::engine::{self, Container, Tone as Dot};
use crate::panes::{detail_bar, detail_body};
use crate::peek::preview;
use crate::popup::{overlay, toasts};
use crate::ports::PortKey;
use crate::theme::{
    ACCENT, BAD, BUSY, GOOD, MUTED, SPINNER, bold, dim, dot, key_style, scrollbar, under_cursor,
};
use crate::verbs::Install;

pub fn draw(f: &mut Frame, app: &App) -> Hits {
    let mut hits = Hits::default();
    let area = f.area();
    if area.width < 20 || area.height < 6 {
        f.render_widget(Paragraph::new("ulak ui needs a bigger terminal"), area);
        return hits;
    }
    let [head, tabs, body, status, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);
    header(f, head, app);
    match &app.screen {
        Screen::Main => {
            tab_bar(f, tabs, app, &mut hits);
            main_body(f, body, app, &mut hits);
        }
        Screen::Detail(d) => {
            detail_bar(f, tabs, app, d, &mut hits);
            detail_body(f, body, app, d);
        }
    }
    status_line(f, status, app, &mut hits);
    footer(f, keys, app, &mut hits);
    toasts(f, body, app);
    overlay(f, area, app, &mut hits);
    hits
}

// ─── header and tabs ────────────────────────────────────────────────

fn header(f: &mut Frame, area: Rect, app: &App) {
    let mut left = vec![
        Span::styled(
            " ulak ",
            Style::new()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];
    match app.here.as_ref().filter(|_| app.here_is_this_server()) {
        Some(h) => {
            left.push(Span::styled(h.identity.clone(), bold()));
            left.push(Span::styled(" → ", dim()));
        }
        None => left.push(Span::styled("server ", dim())),
    }
    left.push(Span::styled(app.dest.clone(), bold()));
    left.push(Span::raw("  "));
    match &app.link {
        Link::Connecting => left.push(Span::styled(
            format!(
                "{} connecting",
                SPINNER[(app.frame as usize) % SPINNER.len()]
            ),
            Style::new().fg(BUSY),
        )),
        Link::Up { .. } if !app.engine => {
            left.push(Span::styled(
                "● Docker is not running",
                Style::new().fg(BAD),
            ));
        }
        Link::Up { .. } => {
            left.push(Span::styled("● ", Style::new().fg(GOOD)));
            if app.events_up {
                left.push(Span::styled("live", dim()));
            } else {
                left.push(Span::styled("refreshing every few seconds", dim()));
            }
        }
        Link::Down { .. } => left.push(Span::styled(
            "✕ unreachable — retrying",
            Style::new().fg(BAD),
        )),
    }
    let left_width: usize = left.iter().map(|s| s.width()).sum();
    let facts = header_facts(app, (area.width as usize).saturating_sub(left_width + 2));
    f.render_widget(Paragraph::new(Line::from(left)), area);
    if !facts.is_empty() {
        let mut spans = Vec::new();
        for (i, (text, warn)) in facts.into_iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled(" · ", dim()));
            }
            spans.push(if warn {
                Span::styled(text, Style::new().fg(BAD).add_modifier(Modifier::BOLD))
            } else {
                Span::styled(text, dim())
            });
        }
        spans.push(Span::raw(" "));
        f.render_widget(
            Paragraph::new(Line::from(spans)).alignment(ratatui::layout::Alignment::Right),
            area,
        );
    }
}

/// The server's facts at the header's right, each with whether it warns,
/// fitted into `room` cells. The least useful go first, but never a
/// warning: low disk is the one fact there worth acting on.
pub fn header_facts(app: &App, room: usize) -> Vec<(String, bool)> {
    let mut facts: Vec<(String, bool)> = Vec::new();
    if let Some(info) = &app.info {
        facts.push((format!("Docker {}", info.version), false));
        facts.push((format!("{} CPU", info.ncpu), false));
        facts.push((gib(info.mem), false));
    }
    let mut short = None;
    if let Some(disk) = &app.disk {
        let free = gib(disk.free_kb.saturating_mul(1024));
        facts.push(if disk.low() {
            short = Some(format!("⚠ {free} free"));
            (format!("⚠ low disk: {free} free"), true)
        } else {
            (format!("{free} free"), false)
        });
    }
    let width = |facts: &[(String, bool)]| {
        facts.iter().map(|(t, _)| t.width()).sum::<usize>() + 3 * facts.len().saturating_sub(1)
    };
    while let Some(i) = facts.iter().rposition(|(_, warn)| !warn)
        && width(&facts) > room
    {
        facts.remove(i);
    }
    // Only the warning is left, and it does not fit: say less of it.
    if width(&facts) > room
        && let (Some(short), Some(last)) = (short, facts.last_mut())
    {
        last.0 = short;
    }
    if width(&facts) > room {
        facts.clear();
    }
    facts
}

fn tab_count(app: &App, tab: Tab) -> Option<usize> {
    match tab {
        Tab::Containers => app.containers_loaded.then_some(app.containers.len()),
        Tab::Images => app.loaded.images.then_some(app.images.len()),
        Tab::Volumes => app.loaded.volumes.then_some(app.volumes.len()),
        Tab::Networks => app.loaded.networks.then_some(app.networks.len()),
        Tab::Project => None,
    }
}

fn tab_bar(f: &mut Frame, area: Rect, app: &App, hits: &mut Hits) {
    let mut spans = vec![Span::raw(" ")];
    let mut x = area.x + 1;
    for (i, tab) in TABS.iter().enumerate() {
        // The Ulak tab is where the service's trouble is spelled out.
        let flagged = *tab == Tab::Project && app.local.service_problem.is_some();
        let label = match tab_count(app, *tab) {
            Some(n) => format!(" {} {} {n} ", i + 1, tab.title()),
            None if flagged => format!(" {} {} ! ", i + 1, tab.title()),
            None => format!(" {} {} ", i + 1, tab.title()),
        };
        let w = label.width() as u16;
        let style = if *tab == app.tab {
            Style::new()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD)
        } else if flagged {
            Style::new().fg(BAD)
        } else {
            Style::new().fg(Color::Gray)
        };
        hits.tabs.push((Rect::new(x, area.y, w, 1), *tab));
        spans.push(Span::styled(label, style));
        spans.push(Span::raw(" "));
        x += w + 1;
    }
    if !app.filter.is_empty() {
        spans.push(Span::styled(
            format!("  filter: {}", app.filter),
            Style::new().fg(BUSY),
        ));
        spans.push(Span::styled("  (esc clears)", dim()));
    }
    if app.tab == Tab::Containers && !app.show_stopped {
        spans.push(Span::styled("  running only (a)", dim()));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

// ─── the main lists ─────────────────────────────────────────────────

fn main_body(f: &mut Frame, area: Rect, app: &App, hits: &mut Hits) {
    if let Some(note) = blocking_note(app) {
        f.render_widget(
            Paragraph::new(note)
                .wrap(Wrap { trim: false })
                .block(Block::new().padding(ratatui::widgets::Padding::new(2, 2, 1, 0))),
            area,
        );
        return;
    }
    let (list, preview_area) = if area.height >= 20 && app.selected().is_some() {
        let [list, preview] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(8)]).areas(area);
        (list, Some(preview))
    } else {
        (area, None)
    };
    match app.tab {
        Tab::Project => project_tab(f, list, app, hits),
        _ => {
            let usage = usage_lines(app);
            let [above, list] =
                Layout::vertical([Constraint::Length(usage.len() as u16), Constraint::Fill(1)])
                    .areas(list);
            f.render_widget(Paragraph::new(usage), above);
            list_rows(f, list, app, hits);
        }
    }
    if let Some(r) = preview_area {
        preview(f, r, app);
    }
}

/// The whole-screen sentence when there is nothing to list yet, or the
/// engine itself is the problem.
fn blocking_note(app: &App) -> Option<Vec<Line<'static>>> {
    if app.tab == Tab::Project {
        return None;
    }
    let spin = SPINNER[(app.frame as usize) % SPINNER.len()];
    if let Link::Down { why, .. } = &app.link
        && !app.containers_loaded
    {
        return Some(vec![
            Line::styled(
                format!("Cannot reach {}", app.dest),
                Style::new().fg(BAD).add_modifier(Modifier::BOLD),
            ),
            Line::raw(""),
            Line::raw(why.clone()),
            Line::raw(""),
            Line::styled(
                "Retrying by itself. Check the link by hand: ulak doctor",
                dim(),
            ),
        ]);
    }
    if !app.containers_loaded {
        return Some(vec![Line::styled(
            format!("{spin} reading Docker on {}…", app.dest),
            Style::new().fg(BUSY),
        )]);
    }
    if !app.engine {
        let mut lines = vec![
            Line::styled(
                format!("Docker does not run on {}", app.dest),
                Style::new().fg(BAD).add_modifier(Modifier::BOLD),
            ),
            Line::raw(""),
        ];
        lines.extend(app.trouble.iter().map(|t| Line::raw(t.clone())));
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            "ulak doctor names what is missing and how to install it",
            dim(),
        ));
        return Some(lines);
    }
    let loading = match app.tab {
        Tab::Images => !app.loaded.images,
        Tab::Volumes => !app.loaded.volumes,
        Tab::Networks => !app.loaded.networks,
        _ => false,
    };
    loading.then(|| {
        vec![Line::styled(
            format!("{spin} reading {}…", app.tab.title().to_lowercase()),
            Style::new().fg(BUSY),
        )]
    })
}

/// `docker system df` above the list, each row with the key that prunes
/// it — and what that key takes, which for volumes is less than Docker's
/// RECLAIMABLE: it counts named volumes too, and `P` keeps those.
fn usage_lines(app: &App) -> Vec<Line<'static>> {
    let rows: &[(&str, &str, &str)] = match app.tab {
        Tab::Images => &[
            ("Images", "", "P prunes unused images"),
            ("Build Cache", "build cache ", "B prunes it"),
        ],
        Tab::Volumes => &[("Local Volumes", "", "P prunes unused anonymous ones")],
        _ => &[],
    };
    rows.iter()
        .filter_map(|(kind, name, key)| {
            let u = app.usage_of(kind)?;
            let mut spans = vec![Span::styled(format!(" {name}"), dim())];
            if name.is_empty() {
                spans.push(Span::styled(
                    format!("{} total · {} in use · ", u.total, u.active),
                    dim(),
                ));
            }
            spans.extend([
                Span::styled(u.size.clone(), bold()),
                Span::styled(" on disk · ", dim()),
                Span::styled(
                    format!("{} reclaimable", u.reclaimable),
                    Style::new().fg(BUSY),
                ),
                Span::styled(format!("  ({key})"), dim()),
            ]);
            Some(Line::from(spans))
        })
        .collect()
}

/// A column: header, width, and whether it is the one that stretches.
struct Col {
    title: &'static str,
    width: usize,
}

/// Keep columns while they fit, least useful dropped first (the order of
/// `cols` is the order they are given up in, from the end).
fn fit_columns(total: usize, fixed: usize, flex_min: usize, cols: Vec<Col>) -> (usize, Vec<Col>) {
    let mut cols = cols;
    loop {
        let used: usize = fixed + cols.iter().map(|c| c.width + 1).sum::<usize>();
        if used + flex_min <= total || cols.is_empty() {
            let flex = total.saturating_sub(used).max(flex_min.min(total));
            return (flex, cols);
        }
        cols.pop();
    }
}

fn list_rows(f: &mut Frame, area: Rect, app: &App, hits: &mut Hits) {
    let rows = app.rows();
    let width = area.width.saturating_sub(1) as usize;
    let sel = &app.sel[TABS.iter().position(|t| *t == app.tab).unwrap_or(0)];
    let empty = match app.tab {
        Tab::Containers => "No containers on this server yet.",
        Tab::Images => "No images on this server.",
        Tab::Volumes => "No volumes on this server.",
        Tab::Networks => "No networks.",
        Tab::Project => "",
    };
    let (head, render): (Line, Box<dyn Fn(Row) -> Line<'static>>) = match app.tab {
        Tab::Containers => {
            let (flex, cols) = fit_columns(
                width,
                4,
                16,
                vec![
                    Col {
                        title: "STATUS",
                        width: 20,
                    },
                    Col {
                        title: "PORTS",
                        width: 22,
                    },
                    Col {
                        title: "CPU",
                        width: 13,
                    },
                    Col {
                        title: "MEMORY",
                        width: 9,
                    },
                    Col {
                        title: "IMAGE",
                        width: 22,
                    },
                ],
            );
            let titles: Vec<&str> = cols.iter().map(|c| c.title).collect();
            let widths: Vec<(String, usize)> = cols
                .iter()
                .map(|c| (c.title.to_string(), c.width))
                .collect();
            let head = header_line(4, "NAME", flex, &titles, &cols);
            (
                head,
                Box::new(move |row| container_row(app, row, flex, &widths, width)),
            )
        }
        Tab::Images => {
            let (flex, cols) = fit_columns(
                width,
                2,
                20,
                vec![
                    Col {
                        title: "SIZE",
                        width: 9,
                    },
                    Col {
                        title: "CREATED",
                        width: 15,
                    },
                    Col {
                        title: "IN USE BY",
                        width: 22,
                    },
                    Col {
                        title: "ID",
                        width: 12,
                    },
                ],
            );
            let titles: Vec<&str> = cols.iter().map(|c| c.title).collect();
            let widths: Vec<(String, usize)> = cols
                .iter()
                .map(|c| (c.title.to_string(), c.width))
                .collect();
            let head = header_line(2, "IMAGE", flex, &titles, &cols);
            (
                head,
                Box::new(move |row| image_row(app, row, flex, &widths)),
            )
        }
        Tab::Volumes => {
            let (flex, cols) = fit_columns(
                width,
                2,
                20,
                vec![
                    Col {
                        title: "PROJECT",
                        width: 16,
                    },
                    Col {
                        title: "DRIVER",
                        width: 8,
                    },
                    Col {
                        title: "SCOPE",
                        width: 6,
                    },
                ],
            );
            let titles: Vec<&str> = cols.iter().map(|c| c.title).collect();
            let widths: Vec<(String, usize)> = cols
                .iter()
                .map(|c| (c.title.to_string(), c.width))
                .collect();
            let head = header_line(2, "VOLUME", flex, &titles, &cols);
            (
                head,
                Box::new(move |row| volume_row(app, row, flex, &widths)),
            )
        }
        Tab::Networks | Tab::Project => {
            let (flex, cols) = fit_columns(
                width,
                2,
                20,
                vec![
                    Col {
                        title: "DRIVER",
                        width: 9,
                    },
                    Col {
                        title: "PROJECT",
                        width: 16,
                    },
                    Col {
                        title: "SCOPE",
                        width: 6,
                    },
                    Col {
                        title: "ID",
                        width: 12,
                    },
                ],
            );
            let titles: Vec<&str> = cols.iter().map(|c| c.title).collect();
            let widths: Vec<(String, usize)> = cols
                .iter()
                .map(|c| (c.title.to_string(), c.width))
                .collect();
            let head = header_line(2, "NETWORK", flex, &titles, &cols);
            (
                head,
                Box::new(move |row| network_row(app, row, flex, &widths)),
            )
        }
    };
    let [head_area, body] =
        Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(area);
    f.render_widget(Paragraph::new(head), head_area);
    if rows.is_empty() {
        let text = if app.filter.is_empty() {
            empty.to_string()
        } else {
            format!("Nothing matches “{}”.", app.filter)
        };
        f.render_widget(
            Paragraph::new(Line::styled(format!("  {text}"), dim())),
            body,
        );
        return;
    }
    let first = scroll_window(sel, rows.len(), body.height as usize);
    hits.list = Some((body, first));
    let lines: Vec<Line> = rows
        .iter()
        .enumerate()
        .skip(first)
        .take(body.height as usize)
        .map(|(i, row)| {
            let line = render(*row);
            if i == sel.index {
                under_cursor(line)
            } else {
                line
            }
        })
        .collect();
    f.render_widget(Paragraph::new(lines), body);
    scrollbar(f, body, rows.len(), first);
}

fn header_line(
    fixed: usize,
    name: &str,
    flex: usize,
    titles: &[&str],
    cols: &[Col],
) -> Line<'static> {
    let mut text = " ".repeat(fixed);
    text.push_str(&fit(name, flex));
    for (t, c) in titles.iter().zip(cols) {
        text.push(' ');
        text.push_str(&fit(t, c.width));
    }
    Line::styled(text, dim().add_modifier(Modifier::BOLD))
}

/// The first row to draw so the selection stays visible, kept between
/// frames so the list does not jump while the cursor moves inside it.
fn scroll_window(sel: &Sel, len: usize, height: usize) -> usize {
    if height == 0 {
        return 0;
    }
    let mut first = sel.offset.get();
    if sel.index < first {
        first = sel.index;
    }
    if sel.index >= first + height {
        first = sel.index + 1 - height;
    }
    first = first.min(len.saturating_sub(height));
    sel.offset.set(first);
    first
}

/// `room` is the cells left of the row once its title is drawn.
pub(crate) fn group_summary(app: &App, group: &Group, room: usize) -> Vec<Span<'static>> {
    let members: Vec<&Container> = group.members.iter().map(|&i| &app.containers[i]).collect();
    let running = members.iter().filter(|c| c.running()).count();
    let bad = members.iter().any(|c| c.tone() == Dot::Bad);
    let mut spans = Vec::new();
    if members.is_empty() {
        spans.push(Span::styled("not running", dim()));
    } else {
        let tone = if bad {
            BAD
        } else if running == members.len() {
            GOOD
        } else if running == 0 {
            MUTED
        } else {
            BUSY
        };
        spans.push(Span::styled(
            format!("{running}/{} running", members.len()),
            Style::new().fg(tone),
        ));
    }
    let mut tail = Vec::new();
    if let Some(d) = &group.declared {
        tail.push(Span::styled(" · ", dim()));
        if d.live {
            match app.stack_status(&group.key) {
                _ if !app.local.service_running => tail.push(Span::styled(
                    "kept live · no service running",
                    Style::new().fg(BAD),
                )),
                Some(st) if st.connection != "up" && !st.connection.is_empty() => {
                    tail.push(Span::styled(
                        format!("kept · link {}", st.connection),
                        Style::new().fg(BAD),
                    ))
                }
                _ => tail.push(Span::styled("kept live by Ulak", Style::new().fg(GOOD))),
            }
        } else {
            tail.push(Span::styled("declared here, not live", dim()));
        }
    }
    if group.current {
        tail.push(Span::styled(
            "  this project",
            Style::new().fg(ACCENT).add_modifier(Modifier::ITALIC),
        ));
    }
    let ports = app.ports_home(&group.key, "");
    if !ports.is_empty() {
        let taken = width_of(&spans) + width_of(&tail) + 3;
        spans.push(Span::styled(" · ", dim()));
        spans.extend(port_spans(&ports, room.saturating_sub(taken)));
    }
    spans.extend(tail);
    spans
}

/// As many `localhost:<port>` as fit in `room` cells; `o` lists them all.
pub fn ports_fitting(ports: &[u32], room: usize) -> (String, usize) {
    let words: Vec<String> = ports.iter().map(|p| format!("localhost:{p}")).collect();
    words_fitting(&words, " ", room)
}

fn port_spans(ports: &[u32], room: usize) -> Vec<Span<'static>> {
    let (shown, hidden) = ports_fitting(ports, room);
    let mut spans = Vec::new();
    if !shown.is_empty() {
        spans.push(Span::styled(shown, Style::new().fg(ACCENT)));
    }
    match (spans.is_empty(), hidden) {
        (_, 0) => {}
        (true, n) => spans.push(Span::styled(format!("{n} ports"), Style::new().fg(ACCENT))),
        (false, n) => spans.push(Span::styled(format!(" +{n}"), dim())),
    }
    spans
}

/// The footer's word for `o`.
fn port_word(key: PortKey) -> &'static str {
    match key {
        PortKey::Open(_) => "open",
        PortKey::List => "ports",
    }
}

fn container_row(
    app: &App,
    row: Row,
    flex: usize,
    cols: &[(String, usize)],
    width: usize,
) -> Line<'static> {
    match row {
        Row::Group(g) => {
            let group = &app.groups[g];
            let folded = app.collapsed.contains(&group.key);
            let mut spans = vec![
                Span::styled(if folded { "▸ " } else { "▾ " }, Style::new().fg(ACCENT)),
                Span::styled(group.title().to_string(), bold()),
                Span::raw("  "),
            ];
            let room = width.saturating_sub(width_of(&spans));
            spans.extend(group_summary(app, group, room));
            pad_line(spans, width)
        }
        Row::Empty(g) => {
            let group = &app.groups[g];
            let hint = if group.driver.is_some() {
                "    nothing running — u starts it (compose up -d)"
            } else {
                "    nothing running"
            };
            pad_line(vec![Span::styled(hint, dim())], width)
        }
        Row::Container(i) => {
            let c = &app.containers[i];
            let mut spans = vec![
                Span::raw("  "),
                dot(c.tone()),
                Span::raw(fit(&short_name(c), flex)),
            ];
            let history = app.history(c);
            for (title, w) in cols {
                spans.push(Span::raw(" "));
                spans.push(match title.as_str() {
                    "STATUS" => {
                        let style = match c.health() {
                            Some(engine::Health::Unhealthy) => Style::new().fg(BAD),
                            Some(engine::Health::Starting) => Style::new().fg(BUSY),
                            _ if c.tone() == Dot::Bad => Style::new().fg(BAD),
                            _ => Style::new(),
                        };
                        Span::styled(fit(&short_status(&c.status), *w), style)
                    }
                    "CPU" => match history.filter(|_| c.running()) {
                        // An idle container's flat line is drawn quiet, so
                        // the eye lands on the ones doing work.
                        Some(h) if h.cpu.iter().rev().take(6).all(|v| *v < 1.0) => {
                            Span::styled(fit(&cpu_cell(h), *w), dim())
                        }
                        Some(h) => Span::styled(fit(&cpu_cell(h), *w), Style::new().fg(ACCENT)),
                        None => Span::raw(fit("", *w)),
                    },
                    "MEMORY" => match history.filter(|_| c.running()) {
                        Some(h) => {
                            Span::raw(fit(h.last.mem_usage.split(" / ").next().unwrap_or(""), *w))
                        }
                        None => Span::raw(fit("", *w)),
                    },
                    "PORTS" => {
                        let home = app.ports_home(&c.project, &c.service);
                        if home.is_empty() {
                            Span::styled(fit(&short_ports(&c.ports), *w), dim())
                        } else {
                            let text = match ports_fitting(&home, *w) {
                                (shown, 0) => shown,
                                (shown, n) if shown.is_empty() => format!("{n} ports"),
                                (shown, n) => format!("{shown} +{n}"),
                            };
                            Span::styled(fit(&text, *w), Style::new().fg(ACCENT))
                        }
                    }
                    "IMAGE" => Span::styled(fit(&c.image, *w), dim()),
                    _ => Span::raw(fit("", *w)),
                });
            }
            pad_line(spans, width)
        }
        _ => Line::raw(""),
    }
}

/// `▁▂▅▃ 12.5%`: the last six samples beside the newest value.
fn cpu_cell(h: &History) -> String {
    let recent: Vec<f64> = h.cpu.iter().rev().take(6).rev().copied().collect();
    format!("{} {:>5.1}%", spark(&recent, 5.0), h.last.cpu)
}

fn image_row(app: &App, row: Row, flex: usize, cols: &[(String, usize)]) -> Line<'static> {
    let Row::Image(i) = row else {
        return Line::raw("");
    };
    let image = &app.images[i];
    let users: Vec<&Container> = app.containers.iter().filter(|c| c.uses(image)).collect();
    let tone = if users.iter().any(|c| c.running()) {
        Dot::Good
    } else if users.is_empty() {
        Dot::Idle
    } else {
        Dot::Busy
    };
    let name_style = if image.dangling() {
        dim()
    } else {
        Style::new()
    };
    let mut spans = vec![
        dot(tone),
        Span::styled(fit(&image.reference(), flex), name_style),
    ];
    for (title, w) in cols {
        spans.push(Span::raw(" "));
        spans.push(match title.as_str() {
            "SIZE" => Span::raw(fit(&image.size, *w)),
            "CREATED" => Span::styled(fit(&image.created_since, *w), dim()),
            "IN USE BY" => {
                let text = match users.as_slice() {
                    [] => String::new(),
                    [one] => short_name(one),
                    [one, rest @ ..] => format!("{} +{}", short_name(one), rest.len()),
                };
                Span::raw(fit(&text, *w))
            }
            "ID" => Span::styled(fit(image.short_id(), *w), dim()),
            _ => Span::raw(fit("", *w)),
        });
    }
    Line::from(spans)
}

fn volume_row(app: &App, row: Row, flex: usize, cols: &[(String, usize)]) -> Line<'static> {
    let Row::Volume(i) = row else {
        return Line::raw("");
    };
    let v = &app.volumes[i];
    let name = if v.anonymous() {
        format!("{}… (anonymous)", &v.name[..12])
    } else {
        v.name.clone()
    };
    let tone = if v.unused { Dot::Idle } else { Dot::Good };
    let mut spans = vec![
        dot(tone),
        Span::styled(
            fit(&name, flex),
            if v.anonymous() { dim() } else { Style::new() },
        ),
    ];
    for (title, w) in cols {
        spans.push(Span::raw(" "));
        spans.push(match title.as_str() {
            "PROJECT" => Span::raw(fit(&v.project, *w)),
            "DRIVER" => Span::styled(fit(&v.driver, *w), dim()),
            "SCOPE" => Span::styled(fit(&v.scope, *w), dim()),
            _ => Span::raw(fit("", *w)),
        });
    }
    Line::from(spans)
}

fn network_row(app: &App, row: Row, flex: usize, cols: &[(String, usize)]) -> Line<'static> {
    let Row::Network(i) = row else {
        return Line::raw("");
    };
    let n = &app.networks[i];
    let used = app
        .containers
        .iter()
        .any(|c| c.running() && c.on_network(&n.name));
    let mut spans = vec![
        dot(if used { Dot::Good } else { Dot::Idle }),
        Span::styled(
            fit(&n.name, flex),
            if n.builtin() { dim() } else { Style::new() },
        ),
    ];
    for (title, w) in cols {
        spans.push(Span::raw(" "));
        spans.push(match title.as_str() {
            "DRIVER" => Span::raw(fit(&n.driver, *w)),
            "PROJECT" => Span::raw(fit(&n.project, *w)),
            "SCOPE" => Span::styled(fit(&n.scope, *w), dim()),
            "ID" => Span::styled(fit(n.short_id(), *w), dim()),
            _ => Span::raw(fit("", *w)),
        });
    }
    Line::from(spans)
}

// ─── the Ulak tab ───────────────────────────────────────────────────

fn project_tab(f: &mut Frame, area: Rect, app: &App, hits: &mut Hits) {
    let [top, list] = Layout::vertical([Constraint::Length(4), Constraint::Fill(1)]).areas(area);
    let service_tone = if app.local.service_problem.is_some() {
        BAD
    } else {
        GOOD
    };
    let mut service = vec![
        Span::styled(" service  ", bold()),
        Span::styled("● ", Style::new().fg(service_tone)),
        Span::raw(if app.local.service_line.is_empty() {
            "…".to_string()
        } else {
            app.local.service_line.clone()
        }),
    ];
    if let Some(how) = app.service_fix() {
        service.push(Span::raw("   "));
        let x = top.x + width_of(&service) as u16;
        let button = service_button(how);
        if app.overlay == Overlay::None {
            hits.keys
                .push((Rect::new(x, top.y, width_of(&button) as u16, 1), "I".into()));
        }
        service.extend(button);
    }
    let mut lines = vec![Line::from(service)];
    if let Some(problem) = &app.local.service_problem {
        lines.push(Line::styled(
            format!("          {problem}"),
            Style::new().fg(BAD),
        ));
    }
    let server = match &app.info {
        Some(i) => format!(
            "{} · Docker {} · {} · {} · {} CPU · {}",
            app.dest,
            i.version,
            i.os,
            i.arch,
            i.ncpu,
            gib(i.mem)
        ),
        None => app.dest.clone(),
    };
    let mut server_line = vec![Span::styled(" server   ", bold()), Span::raw(server)];
    let mut warning = None;
    if let Some(d) = &app.disk {
        let free = gib(d.free_kb.saturating_mul(1024));
        let total = gib(d.total_kb.saturating_mul(1024));
        if d.low() {
            // A line of its own: at the end of the server's it is the
            // first thing a window cuts.
            warning = Some(Line::from(vec![
                Span::styled(" disk     ", bold()),
                Span::styled(
                    format!("⚠ low disk: {free} free of {total} — builds may fail"),
                    Style::new().fg(BAD),
                ),
            ]));
        } else {
            server_line.push(Span::styled(
                format!(" · disk {free} free of {total}"),
                dim(),
            ));
        }
    }
    lines.push(Line::from(server_line));
    lines.extend(warning);
    f.render_widget(Paragraph::new(lines), top);

    let rows = app.rows();
    let width = list.width.saturating_sub(1) as usize;
    let [head_area, body] =
        Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(list);
    f.render_widget(
        Paragraph::new(Line::styled(
            format!(
                "  {:<22} {:<18} {:<10} {}",
                "STACK", "SERVER", "STATE", "LINK · PORTS · SYNC"
            ),
            dim().add_modifier(Modifier::BOLD),
        )),
        head_area,
    );
    if rows.is_empty() {
        f.render_widget(
            Paragraph::new(vec![
                Line::styled("  No stack is declared on this machine yet.", dim()),
                Line::styled("  In a Compose project: ulak docker compose up -d", dim()),
            ]),
            body,
        );
        return;
    }
    let sel = &app.sel[TABS.iter().position(|t| *t == Tab::Project).unwrap_or(0)];
    let first = scroll_window(sel, rows.len(), body.height as usize);
    hits.list = Some((body, first));
    let lines: Vec<Line> = rows
        .iter()
        .enumerate()
        .skip(first)
        .take(body.height as usize)
        .map(|(i, row)| {
            let line = stack_row(app, *row, width);
            if i == sel.index {
                under_cursor(line)
            } else {
                line
            }
        })
        .collect();
    f.render_widget(Paragraph::new(lines), body);
}

fn stack_row(app: &App, row: Row, width: usize) -> Line<'static> {
    let (identity, dest, live, declared) = match row {
        Row::Here => match &app.here {
            Some(h) => {
                let declared = app
                    .local
                    .catalog
                    .iter()
                    .find(|(_, d)| d.identity == h.identity && d.destination == h.dest)
                    .map(|(_, d)| d.live);
                (
                    h.identity.clone(),
                    h.dest.clone(),
                    declared.unwrap_or(false),
                    declared.is_some(),
                )
            }
            None => return Line::raw(""),
        },
        Row::Stack(i) => match app.local.catalog.get(i) {
            Some((_, d)) => (d.identity.clone(), d.destination.clone(), d.live, true),
            None => return Line::raw(""),
        },
        _ => return Line::raw(""),
    };
    let id = crate::intent::stack_id(&dest, &identity);
    let status = app
        .local
        .statuses
        .iter()
        .find(|(sid, _)| *sid == id)
        .map(|(_, s)| s);
    let state = match (declared, live) {
        (false, _) => Span::styled(fit("not up yet", 10), dim()),
        (true, true) => Span::styled(fit("live", 10), Style::new().fg(GOOD)),
        (true, false) => Span::styled(fit("idle", 10), dim()),
    };
    let mut detail: Vec<Span> = Vec::new();
    let mut synced = Vec::new();
    if live && let Some(st) = status {
        // A stopped service's last word is history: its link is not up.
        if app.local.service_running {
            let tone = if st.connection == "up" { GOOD } else { BAD };
            detail.push(Span::styled(
                format!("link {}", st.connection),
                Style::new().fg(tone),
            ));
        } else {
            detail.push(Span::styled("no service running", Style::new().fg(BAD)));
        }
        if st.last_sync_unix > 0 {
            synced.push(Span::styled(
                format!(" · synced {} ago", ago(app.clock, st.last_sync_unix)),
                dim(),
            ));
        }
    }
    let here = row == Row::Here;
    let mut spans = vec![
        Span::styled(
            if live { "● " } else { "○ " },
            Style::new().fg(if live { GOOD } else { MUTED }),
        ),
        Span::styled(fit(&identity, 22), if here { bold() } else { Style::new() }),
        Span::raw(" "),
        Span::styled(
            fit(&dest, 18),
            if dest == app.dest {
                Style::new()
            } else {
                dim()
            },
        ),
        Span::raw(" "),
        state,
        Span::raw(" "),
    ];
    let ports: Vec<u32> = app
        .forwards(&id, "")
        .iter()
        .filter(|f| f.open)
        .map(|f| f.port)
        .collect();
    if !ports.is_empty() {
        let mine = if here { "  this project".width() } else { 0 };
        let taken = width_of(&spans) + width_of(&detail) + width_of(&synced) + mine + 3;
        detail.push(Span::styled(" · ", dim()));
        detail.extend(port_spans(&ports, width.saturating_sub(taken)));
    }
    spans.extend(detail);
    spans.extend(synced);
    if here {
        spans.push(Span::styled(
            "  this project",
            Style::new().fg(ACCENT).add_modifier(Modifier::ITALIC),
        ));
    }
    pad_line(spans, width)
}

// ─── status, keys, notices ──────────────────────────────────────────

fn status_line(f: &mut Frame, area: Rect, app: &App, hits: &mut Hits) {
    let running: Vec<&TaskView> = app.tasks.iter().filter(|t| t.running()).collect();
    let line = if let Some(t) = running.last() {
        let spin = SPINNER[(app.frame as usize) % SPINNER.len()];
        let mut spans = vec![
            Span::styled(format!(" {spin} "), Style::new().fg(BUSY)),
            Span::styled(t.title.clone(), bold()),
        ];
        if running.len() > 1 {
            spans.push(Span::styled(
                format!(" (+{} more)", running.len() - 1),
                dim(),
            ));
        }
        if let Some(last) = t.lines.iter().rev().find(|l| !l.trim().is_empty()) {
            spans.push(Span::styled(format!("  {}", last.trim()), dim()));
        }
        Line::from(spans)
    } else if let Link::Down { why, .. } = &app.link {
        Line::styled(format!(" ✕ {why}"), Style::new().fg(BAD))
    } else if let Some(t) = app.trouble.first() {
        Line::styled(format!(" ! {t}"), Style::new().fg(BUSY))
    } else if let (Some(problem), Some(how)) = (&app.local.service_problem, app.service_fix()) {
        // On every tab, not just the Ulak one: without the service no
        // port comes home, and the ports are what people look for. The
        // fix it names is a button beside it.
        let button = service_button(how);
        let w = width_of(&button) as u16;
        let text = vec![Span::styled(format!(" ! {problem}"), Style::new().fg(BAD))];
        if area.width < w + 20 {
            f.render_widget(Paragraph::new(Line::from(text)), area);
            return;
        }
        let [left, right] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(w + 1)]).areas(area);
        // Under a dialog it is no button: a click there is outside the
        // dialog, which closes it.
        if app.overlay == Overlay::None {
            hits.keys
                .push((Rect::new(right.x + 1, right.y, w, 1), "I".into()));
        }
        f.render_widget(Paragraph::new(pad_line(text, left.width as usize)), left);
        f.render_widget(
            Paragraph::new(Line::from(button)).alignment(ratatui::layout::Alignment::Right),
            right,
        );
        return;
    } else {
        Line::raw("")
    };
    f.render_widget(Paragraph::new(line), area);
}

/// `I install it`, `I start it` or `I restart it`: the key that runs the
/// fix every service problem names, saying what it does (`App::service_fix`).
fn service_button(how: Install) -> Vec<Span<'static>> {
    vec![
        Span::styled("I", key_style()),
        Span::raw(" "),
        Span::styled(how.button(), Style::new().fg(Color::Gray)),
    ]
}

fn footer(f: &mut Frame, area: Rect, app: &App, hits: &mut Hits) {
    let keys = fitting(hints(app), area.width as usize);
    let mut spans = vec![Span::raw(" ")];
    let mut used = 1;
    for (k, label) in keys {
        let w = k.width() + label.width() + 3;
        if used + w > area.width as usize {
            break;
        }
        hits.keys.push((
            Rect::new(area.x + used as u16, area.y, (w - 2) as u16, 1),
            k.clone(),
        ));
        spans.push(Span::styled(k, key_style()));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(label, Style::new().fg(Color::Gray)));
        spans.push(Span::raw("  "));
        used += w;
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The hints that fit in `width` cells. A row with more keys than room
/// loses its last ones first: `?` and `q` stay, because they are how
/// every other key is found and how to leave.
pub fn fitting(hints: Vec<(String, String)>, width: usize) -> Vec<(String, String)> {
    let cost = |(k, label): &(String, String)| k.width() + label.width() + 3;
    let kept = |k: &str| k == "?" || k == "q";
    let reserved: usize = hints.iter().filter(|h| kept(&h.0)).map(cost).sum();
    let mut room = width.saturating_sub(1 + reserved);
    let mut full = false;
    let mut out = Vec::new();
    for hint in hints {
        if !kept(&hint.0) {
            let w = cost(&hint);
            full = full || w > room;
            if full {
                continue;
            }
            room -= w;
        }
        out.push(hint);
    }
    out
}

/// The keys that do something for what is selected, most useful first.
pub fn hints(app: &App) -> Vec<(String, String)> {
    let h = |k: &str, l: &str| (k.to_string(), l.to_string());
    match &app.overlay {
        Overlay::Input(input) => {
            return match input.prompt {
                Prompt::Filter => vec![h("⏎", "keep"), h("esc", "clear")],
                Prompt::Search => vec![h("⏎", "find"), h("esc", "cancel")],
                Prompt::Command => vec![h("⏎", "run as ulak docker …"), h("esc", "cancel")],
            };
        }
        Overlay::Confirm(_) => {
            return vec![
                h("y", "yes"),
                h("n", "no"),
                h("←→", "choose"),
                h("⏎", "answer"),
            ];
        }
        Overlay::Tasks { .. } => {
            return vec![
                h("↑↓", "task"),
                h("PgUp/PgDn", "output"),
                h("x", "stop it"),
                h("esc", "close"),
            ];
        }
        Overlay::Servers { .. } => {
            return vec![h("↑↓", "server"), h("⏎", "switch"), h("esc", "close")];
        }
        Overlay::Ports(_) => {
            return vec![
                h("↑↓", "port"),
                h("⏎", "open"),
                h("1-9", "open that one"),
                h("y", "copy"),
                h("esc", "close"),
            ];
        }
        Overlay::Help { .. } => return vec![h("↑↓", "scroll"), h("any other key", "close")],
        Overlay::Leaving { .. } => return vec![h("q", "leave now")],
        Overlay::None => {}
    }
    let mut out = Vec::new();
    match &app.screen {
        Screen::Detail(d) => {
            match d.pane {
                Pane::Logs => {
                    let follow = d.logs.as_ref().is_some_and(|l| l.follow);
                    out.push(h("f", if follow { "pause" } else { "follow" }));
                    out.push(h("/", "search"));
                    out.push(h("n/N", "older/newer match"));
                    out.push(h("w", "wrap"));
                    out.push(h("t", "time"));
                }
                Pane::Inspect => {
                    match d.inspect.format {
                        Format::Summary => out.push(h("v", "raw JSON")),
                        Format::Json if !d.inspect.other.is_empty() => out.push(h("v", "summary")),
                        _ => {}
                    }
                    if d.subject == Subject::ServiceLog {
                        out.push(h("L", "read again"));
                    }
                    out.push(h("↑↓", "scroll"));
                    out.push(h("/", "search"));
                    out.push(h("n/N", "next/prev"));
                }
                Pane::Stats => {}
            }
            if let Subject::Container(id) = &d.subject
                && let Some(c) = app.container_by_id(id)
            {
                if d.panes().len() > 1 {
                    out.push(h("tab", "pane"));
                }
                if c.running() {
                    out.push(h("e", "shell"));
                }
                out.push(h("s", if c.running() { "stop" } else { "start" }));
                out.push(h("r", "restart"));
            }
            out.push(h("esc", "back"));
        }
        Screen::Main => {
            match app.selected() {
                Some(Row::Container(i)) => {
                    let c = &app.containers[i];
                    out.push(h("⏎", "logs"));
                    if c.running() {
                        out.push(h("e", "shell"));
                    }
                    out.push(h(
                        "s",
                        if c.running() {
                            "stop"
                        } else if c.paused() {
                            "resume"
                        } else {
                            "start"
                        },
                    ));
                    out.push(h("r", "restart"));
                    out.push(h("d", "delete"));
                    let stack = crate::intent::stack_id(&app.dest, &c.project);
                    if let Some(k) = app.port_key(&stack, &c.service) {
                        out.push(h("o", port_word(k)));
                    }
                    out.push(h("i", "inspect"));
                    out.push(h("p", "pause"));
                }
                Some(Row::Group(g) | Row::Empty(g)) => {
                    let group = &app.groups[g];
                    out.push(h("⏎", "fold"));
                    if !group.members.is_empty() {
                        out.push(h("l", "logs"));
                    }
                    let stack = crate::intent::stack_id(&app.dest, &group.key);
                    if let Some(k) = app.port_key(&stack, "") {
                        out.push(h("o", port_word(k)));
                    }
                    if group.driver.is_some() {
                        out.push(h("u", "up"));
                        out.push(h("D", "down"));
                        out.push(h("S", "sync"));
                    }
                    if !group.members.is_empty() {
                        let running = group.members.iter().any(|&i| app.containers[i].running());
                        out.push(h("s", if running { "stop" } else { "start" }));
                        out.push(h("r", "restart"));
                    }
                }
                Some(Row::Image(_)) => {
                    out.push(h("⏎", "inspect"));
                    out.push(h("p", "pull"));
                    out.push(h("d", "delete"));
                }
                Some(Row::Volume(_)) | Some(Row::Network(_)) => {
                    out.push(h("⏎", "inspect"));
                    out.push(h("d", "delete"));
                }
                Some(row @ (Row::Here | Row::Stack(_))) => {
                    out.push(h("⏎", "show"));
                    if let Some((identity, dest, _)) = app.stack_of(row) {
                        let stack = crate::intent::stack_id(&dest, &identity);
                        if let Some(k) = app.port_key(&stack, "") {
                            out.push(h("o", port_word(k)));
                        }
                    }
                    out.push(h("u", "up"));
                    out.push(h("D", "down"));
                    out.push(h("S", "sync"));
                    out.push(h("c", "doctor"));
                }
                None => {}
            }
            // The tab's own verb, which needs no row. `B` is named beside
            // the build cache's numbers instead: one more hint here pushes
            // `?` and `q` off a 100-column footer. A stack's `B` and `p`
            // are left to help for the same reason.
            if matches!(app.tab, Tab::Images | Tab::Volumes | Tab::Networks) {
                out.push(h("P", "prune"));
            }
            if app.tab == Tab::Project {
                out.push(h("L", "service log"));
            }
            out.push(h("/", "filter"));
            out.push(h("tab", "next tab"));
        }
    }
    if !app.tasks.is_empty() {
        out.push(h("T", "tasks"));
    }
    out.push(h(":", "command"));
    out.push(h("?", "help"));
    if matches!(app.screen, Screen::Main) {
        out.push(h("q", "quit"));
    }
    out
}

// ─── small helpers ──────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{app, code, declare, key};
    use crate::cells::forward_target;
    use crate::peek::stack_preview;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::time::Instant;

    fn render(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|f| {
                draw(f, app);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buffer.area.height {
            let mut line = String::new();
            for x in 0..buffer.area.width {
                line.push_str(buffer[(x, y)].symbol());
            }
            out.push_str(line.trim_end());
            out.push('\n');
        }
        out
    }

    #[test]
    fn the_containers_screen_groups_stacks_and_names_the_keys() {
        let a = app();
        insta::assert_snapshot!(render(&a, 110, 24));
    }

    #[test]
    fn a_narrow_terminal_drops_columns_instead_of_squeezing_them() {
        let a = app();
        let text = render(&a, 60, 16);
        assert!(
            text.contains("demo-db-1") || text.contains("db-1"),
            "{text}"
        );
        assert!(
            !text.contains("IMAGE"),
            "image is the first column to go:\n{text}"
        );
        for line in text.lines() {
            assert!(line.width() <= 60, "{line}");
        }
    }

    #[test]
    fn a_confirm_dialog_offers_no_first() {
        let mut a = app();
        a.on_key(
            code(ratatui::crossterm::event::KeyCode::Down),
            Instant::now(),
        );
        a.on_key(key('d'), Instant::now());
        insta::assert_snapshot!(render(&a, 90, 20));
    }

    #[test]
    fn the_quitting_dialog_names_what_it_waits_for_and_its_button_is_q() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut a = app();
        a.on_key(code(KeyCode::Down), Instant::now());
        a.on_key(key('r'), Instant::now());
        a.on_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Instant::now(),
        );
        let mut terminal = Terminal::new(TestBackend::new(90, 20)).unwrap();
        let mut hits = Hits::default();
        terminal.draw(|f| hits = draw(f, &a)).unwrap();
        let buffer = terminal.backend().buffer();
        let text = render(&a, 90, 20);
        assert!(text.contains("Quitting"), "{text}");
        assert!(
            text.contains("Stopping 1 task, and waiting up to 4s"),
            "{text}"
        );
        assert!(text.contains(&a.tasks[0].title), "{text}");
        let dialog = hits.dialog.expect("a dialog frame");
        let (button, _) = hits
            .keys
            .iter()
            .find(|(r, k)| k == "q" && dialog.contains(r.as_position()))
            .expect("a q button inside the dialog");
        let cells: String = (button.x..button.right())
            .map(|x| buffer[(x, button.y)].symbol().to_string())
            .collect();
        assert_eq!(cells, " q  leave now, killing what is left", "{text}");
    }

    /// What `draw` registered, and the cells under one hit.
    fn drawn(a: &App, width: u16, height: u16) -> (Hits, Terminal<TestBackend>) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut hits = Hits::default();
        terminal.draw(|f| hits = draw(f, a)).unwrap();
        (hits, terminal)
    }

    fn cells(terminal: &Terminal<TestBackend>, r: Rect) -> String {
        let buffer = terminal.backend().buffer();
        (r.x..r.right())
            .map(|x| buffer[(x, r.y)].symbol().to_string())
            .collect()
    }

    #[test]
    fn ports_fit_their_room_and_count_the_rest() {
        let ports = [3000, 8080, 9090];
        assert_eq!(
            ports_fitting(&ports, 200),
            ("localhost:3000 localhost:8080 localhost:9090".into(), 0)
        );
        // Two and their " +1" are 32 cells; a third would not fit.
        assert_eq!(
            ports_fitting(&ports, 32),
            ("localhost:3000 localhost:8080".into(), 1)
        );
        assert_eq!(ports_fitting(&ports, 31), ("localhost:3000".into(), 2));
        assert_eq!(ports_fitting(&ports, 16), (String::new(), 3));
        assert_eq!(ports_fitting(&[], 10), (String::new(), 0));
    }

    #[test]
    fn a_row_with_more_keys_than_room_loses_its_last_ones_never_help_or_quit() {
        let h = |k: &str, l: &str| (k.to_string(), l.to_string());
        let hints = vec![
            h("⏎", "logs"),
            h("e", "shell"),
            h("r", "restart"),
            h("/", "filter"),
            h("?", "help"),
            h("q", "quit"),
        ];
        let keys = |width| {
            fitting(hints.clone(), width)
                .into_iter()
                .map(|(k, _)| k)
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(200), ["⏎", "e", "r", "/", "?", "q"]);
        // " " + "⏎ logs  " + "e shell  " is 18, "? help  q quit  " 16.
        assert_eq!(keys(34), ["⏎", "e", "?", "q"]);
        // "/ filter" would fit where "r restart" did not, but the row's
        // keys keep their order: once one is dropped, so is the rest.
        assert_eq!(keys(44), ["⏎", "e", "?", "q"]);
        assert_eq!(keys(45), ["⏎", "e", "r", "?", "q"]);
    }

    #[test]
    fn the_ports_list_numbers_every_port_and_says_why_one_would_not_answer() {
        let mut a = app();
        declare(
            &mut a,
            "demo",
            true,
            &[
                (3000, "web", true),
                (5432, "db", false),
                (8080, "web", true),
            ],
        );
        a.local.statuses[0].1.tunnels[2].service_running = Some(false);
        a.on_key(key('o'), Instant::now());
        let (hits, terminal) = drawn(&a, 100, 24);
        let text = render(&a, 100, 24);
        assert!(text.contains(" Ports · demo "), "{text}");
        assert!(text.contains(" 1 localhost:3000  web"), "{text}");
        assert!(
            text.contains(
                " 2 localhost:5432  db   not tunneled: something here holds it (lsof -i :5432)"
            ),
            "{text}"
        );
        assert!(
            text.contains(" 3 localhost:8080  web  no container is running for it"),
            "{text}"
        );
        let (picks, first) = hits.picks.expect("its rows can be clicked");
        assert_eq!(first, 0);
        assert!(
            cells(&terminal, Rect::new(picks.x, picks.y, picks.width, 1))
                .contains("localhost:3000")
        );
        assert!(hits.dialog.is_some_and(|d| d.contains(picks.as_position())));
        assert_eq!(
            hints(&a).into_iter().map(|(k, _)| k).collect::<Vec<_>>(),
            ["↑↓", "⏎", "1-9", "y", "esc"]
        );
    }

    /// A port `[forward] remap` moved shows the server's number after the
    /// service, in the ports list and on the stack's preview; the plain
    /// ports beside it read exactly as before.
    #[test]
    fn a_remapped_port_names_the_server_port_it_reaches() {
        assert_eq!(forward_target("db", Some(5432)), "db:5432");
        assert_eq!(forward_target("db", None), "db");

        let mut a = app();
        declare(
            &mut a,
            "demo",
            true,
            &[
                (3000, "web", true),
                (15432, "db", true),
                (16379, "cache", false),
            ],
        );
        a.local.statuses[0].1.tunnels[1].remote_port = Some(5432);
        a.local.statuses[0].1.tunnels[2].remote_port = Some(6379);
        a.on_key(key('o'), Instant::now());
        let text = render(&a, 100, 24);
        assert!(text.contains(" 1 localhost:3000   web  "), "{text}");
        assert!(text.contains(" 2 localhost:15432  db:5432"), "{text}");
        assert!(
            text.contains(
                " 3 localhost:16379  cache:6379  not tunneled: something here holds it (lsof -i :16379)"
            ),
            "{text}"
        );

        let (_, lines) = stack_preview(&a, Row::Here, 100);
        let preview: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        let tunnels = preview
            .iter()
            .find(|l| l.starts_with(" tunnels "))
            .unwrap_or_else(|| panic!("{preview:?}"));
        assert!(
            tunnels.contains("localhost:3000→web ")
                && tunnels.contains("localhost:15432→db:5432")
                && tunnels.contains("localhost:16379→cache:6379 (not tunneled)"),
            "{tunnels}"
        );
    }

    /// An extra port is offered by `o` like any other and reads
    /// `server:<port>`, with no "no container" note since no service owns
    /// it. A reverse tunnel shows on the stack's preview, server first,
    /// and never in the `o` list: it points back at this machine.
    #[test]
    fn an_extra_port_opens_like_any_other_and_a_reverse_one_is_only_shown() {
        let mut a = app();
        declare(
            &mut a,
            "demo",
            true,
            &[(3000, "web", true), (9000, "", true)],
        );
        {
            let st = &mut a.local.statuses[0].1;
            st.tunnels[1].remote_port = Some(9000);
            st.tunnels[1].service_running = None;
            st.reverse = vec![
                crate::intent::ReverseState {
                    remote_port: 9003,
                    local_port: 9003,
                    open: true,
                },
                crate::intent::ReverseState {
                    remote_port: 18000,
                    local_port: 8000,
                    open: false,
                },
            ];
        }
        a.on_key(key('o'), Instant::now());
        let text = render(&a, 100, 24);
        assert!(text.contains(" 1 localhost:3000  web"), "{text}");
        assert!(text.contains(" 2 localhost:9000  server:9000"), "{text}");
        assert!(!text.contains("no container"), "{text}");
        assert!(
            !text.contains(" 3 localhost") && !text.contains(" localhost:9003  "),
            "a reverse tunnel is not something to open: {text}"
        );

        let (_, lines) = stack_preview(&a, Row::Here, 120);
        let preview: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        let tunnels = preview
            .iter()
            .find(|l| l.starts_with(" tunnels "))
            .unwrap_or_else(|| panic!("{preview:?}"));
        assert!(tunnels.contains("localhost:9000→server:9000"), "{tunnels}");
        let reverse = preview
            .iter()
            .find(|l| l.starts_with(" reverse "))
            .unwrap_or_else(|| panic!("{preview:?}"));
        assert!(
            reverse.contains("server:9003→localhost:9003")
                && reverse.contains("server:18000→localhost:8000 (refused)"),
            "{reverse}"
        );
    }

    #[test]
    fn a_stacks_row_shows_the_ports_that_fit_and_counts_the_rest() {
        let mut a = app();
        let ports: Vec<(u32, &str, bool)> = (0..8).map(|i| (3000 + i, "web", true)).collect();
        declare(&mut a, "demo", true, &ports);
        let row = |text: &str| {
            text.lines()
                .find(|l| l.contains("▾ demo"))
                .unwrap()
                .to_string()
        };
        let wide = render(&a, 220, 24);
        assert!(
            row(&wide).contains("localhost:3007") && !row(&wide).contains(" +"),
            "{wide}"
        );
        let narrow = render(&a, 100, 24);
        let line = row(&narrow);
        assert!(
            line.contains("localhost:3000 localhost:3001 +6"),
            "{narrow}"
        );
        assert!(
            line.contains("kept live by Ulak") && line.contains("this project"),
            "the rest of the row still fits: {line}"
        );
        assert!(narrow.lines().all(|l| l.width() <= 100), "{narrow}");
        // `o` on that row lists them; the footer says so.
        assert!(
            hints(&a).contains(&("o".to_string(), "ports".to_string())),
            "{:?}",
            hints(&a)
        );
    }

    /// A conflict the service holds is on the stack's preview, by name,
    /// and a stack with none reads exactly as it did.
    #[test]
    fn a_stacks_preview_names_the_files_held_as_conflicts() {
        let mut a = app();
        declare(&mut a, "demo", true, &[(8080, "web", true)]);
        a.on_key(key('5'), Instant::now());
        let quiet = render(&a, 120, 24);
        assert!(!quiet.contains("conflict"), "{quiet}");

        a.local.statuses[0].1.conflicts = (0..6).map(|i| format!("src/file{i}.rs")).collect();
        let (_, lines) = stack_preview(&a, Row::Here, 60);
        let text: Vec<String> = lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        let line = text
            .iter()
            .find(|l| l.starts_with(" conflict "))
            .unwrap_or_else(|| panic!("{text:?}"));
        assert!(line.contains("src/file0.rs"), "{line}");
        assert!(line.contains("  +"), "what does not fit is counted: {line}");
        assert!(line.width() <= 60, "{line}");
        let shown = render(&a, 120, 24);
        assert!(
            shown.contains(" conflict src/file0.rs  src/file1.rs"),
            "{shown}"
        );
    }

    #[test]
    fn the_ulak_tab_shows_no_link_or_port_while_no_service_runs() {
        let mut a = app();
        declare(&mut a, "demo", true, &[(8080, "web", true)]);
        a.on_key(key('5'), Instant::now());
        let text = render(&a, 120, 24);
        assert!(
            text.contains("link up") && text.contains("localhost:8080"),
            "{text}"
        );
        a.local.service_running = false;
        a.local.service_problem = Some(
            "the service agent is installed but nothing is running — now: ulak service install"
                .into(),
        );
        let text = render(&a, 120, 24);
        assert!(
            !text.contains("link up") && !text.contains("localhost:8080"),
            "a stopped service's last report is history:\n{text}"
        );
        assert!(text.contains("no service running"), "{text}");
        let (hits, terminal) = drawn(&a, 120, 24);
        let buttons: Vec<String> = hits
            .keys
            .iter()
            .filter(|(_, k)| k == "I")
            .map(|(r, _)| cells(&terminal, *r))
            .collect();
        assert_eq!(
            buttons,
            ["I start it", "I start it"],
            "beside the service's line, and beside its problem below"
        );
    }

    #[test]
    fn a_service_problem_is_said_on_every_tab_with_its_fix_as_a_button() {
        let mut a = app();
        a.local.service_running = true;
        a.local.service_installed = true;
        a.local.service_problem =
            Some("the running service is v0.1.0 and this ulak is v0.2.0".into());
        let (hits, terminal) = drawn(&a, 100, 24);
        let (r, _) = hits
            .keys
            .iter()
            .find(|(_, k)| k == "I")
            .expect("an I button on the Containers tab");
        assert_eq!(cells(&terminal, *r), "I restart it");
        let status = cells(&terminal, Rect::new(0, r.y, 100, 1));
        assert!(
            status.starts_with(" ! the running service is v0.1.0"),
            "{status}"
        );
        assert_eq!(
            terminal.backend().buffer()[(1, r.y)].fg,
            BAD,
            "said as a fault"
        );
        // Under a dialog it is no button: a click there closes the dialog.
        a.on_key(key('?'), Instant::now());
        let (hits, _) = drawn(&a, 100, 24);
        assert!(!hits.keys.iter().any(|(_, k)| k == "I"), "{:?}", hits.keys);
    }

    #[test]
    fn the_help_screen_lists_every_section() {
        let mut a = app();
        a.on_key(key('?'), Instant::now());
        let text = render(&a, 100, 50);
        for section in [
            "Everywhere",
            "Containers",
            "Stacks",
            "Logs",
            "Destructive actions always ask",
            "github.com/syy/ulak/issues",
        ] {
            assert!(text.contains(section), "missing {section}:\n{text}");
        }
        // Too short for one column and too narrow for two: it scrolls.
        let text = render(&a, 70, 24);
        assert!(
            text.contains("Everywhere") && !text.contains("Destructive"),
            "{text}"
        );
        a.on_key(
            code(ratatui::crossterm::event::KeyCode::PageDown),
            Instant::now(),
        );
        a.on_key(
            code(ratatui::crossterm::event::KeyCode::PageDown),
            Instant::now(),
        );
        a.on_key(
            code(ratatui::crossterm::event::KeyCode::PageDown),
            Instant::now(),
        );
        let text = render(&a, 70, 24);
        assert!(text.contains("Destructive"), "{text}");
        // Wide and short: two columns, everything at once.
        let text = render(&a, 120, 30);
        assert!(
            text.contains("Everywhere") && text.contains("Destructive"),
            "{text}"
        );
    }

    fn with_disk(free_gib: u64, total_gib: u64) -> App {
        let mut a = app();
        a.info = Some(engine::Info {
            version: "29.6.2".into(),
            os: "Ubuntu 24.04.3 LTS".into(),
            arch: "x86_64".into(),
            ncpu: 4,
            mem: 8 << 30,
            ..engine::Info::default()
        });
        a.disk = Some(engine::Disk {
            total_kb: total_gib << 20,
            used_kb: (total_gib - free_gib) << 20,
            free_kb: free_gib << 20,
        });
        a
    }

    #[test]
    fn low_disk_warns_in_the_header_and_is_the_last_fact_a_narrow_one_drops() {
        let roomy = with_disk(57, 80);
        let text = render(&roomy, 110, 24);
        let top = text.lines().next().unwrap();
        assert!(
            top.contains("57.0 GiB free") && !top.contains("low disk"),
            "{top}"
        );

        let low = with_disk(3, 80);
        let text = render(&low, 110, 24);
        let top = text.lines().next().unwrap();
        assert!(top.contains("Docker 29.6.2"), "{top}");
        assert!(top.contains("⚠ low disk: 3.0 GiB free"), "{top}");
        // A narrow header sheds the other facts first, never the warning.
        assert_eq!(
            header_facts(&low, 30),
            [("⚠ low disk: 3.0 GiB free".to_string(), true)]
        );
        assert_eq!(
            header_facts(&roomy, 13),
            [("Docker 29.6.2".to_string(), false)]
        );
        let text = render(&low, 80, 24);
        assert!(text.lines().next().unwrap().contains("low disk"), "{text}");
        // Narrower still, it says less rather than nothing.
        assert_eq!(
            header_facts(&low, 16),
            [("⚠ 3.0 GiB free".to_string(), true)]
        );
        let text = render(&low, 66, 24);
        assert!(
            text.lines().next().unwrap().contains("⚠ 3.0 GiB free"),
            "{text}"
        );
        // The Ulak tab says it too, with what it costs.
        let mut low = low;
        low.on_key(key('5'), Instant::now());
        let text = render(&low, 110, 24);
        assert!(
            text.contains("⚠ low disk: 3.0 GiB free of 80.0 GiB — builds may fail"),
            "{text}"
        );
        assert!(text.contains("L service log"), "{text}");
    }

    #[test]
    fn the_service_log_and_a_containers_summary_name_their_own_keys() {
        let now = Instant::now();
        let mut a = app();
        a.on_key(key('5'), now);
        let fx = a.on_key(key('L'), now);
        let [crate::app::Effect::ServiceLog { req }] = fx[..] else {
            panic!("{fx:?}");
        };
        a.on_msg(
            crate::feed::Msg::Fetched {
                req,
                result: Ok("12:00:01 sync demo: 3 files\n12:00:02 ERROR conflict on app.py".into()),
            },
            now,
        );
        let text = render(&a, 110, 24);
        assert!(text.contains("service log"), "{text}");
        assert!(text.contains("ERROR conflict on app.py"), "{text}");
        assert!(text.contains("L read again"), "{text}");
        assert!(!text.contains("v raw JSON"), "{text}");
        // No log yet is the first run's answer, and its fix is the last
        // thing it says: wrapped, never cut.
        let fx = a.on_key(key('L'), now);
        let [crate::app::Effect::ServiceLog { req }] = fx[..] else {
            panic!("{fx:?}");
        };
        let why = "the background service has not written a log on this machine yet (/Users/someone/Library/Application Support/ulak/service/service.log does not exist) — only the installed service writes it — install and start it: ulak service install";
        a.on_msg(
            crate::feed::Msg::Fetched {
                req,
                result: Err(why.into()),
            },
            now,
        );
        let text = render(&a, 80, 24);
        assert!(text.contains("cannot show the service log"), "{text}");
        assert!(text.contains("ulak service install"), "{text}");

        let mut a = app();
        a.on_key(code(ratatui::crossterm::event::KeyCode::Down), now);
        let fx = a.on_key(key('i'), now);
        let [crate::app::Effect::Fetch { req, .. }] = fx[..] else {
            panic!("{fx:?}");
        };
        a.on_msg(
            crate::feed::Msg::Fetched {
                req,
                result: Ok(crate::app::tests::INSPECT.into()),
            },
            now,
        );
        let text = render(&a, 110, 24);
        assert!(text.contains("Environment  values hidden"), "{text}");
        assert!(
            text.contains("DB_PASSWORD=***") && !text.contains("hunter2"),
            "{text}"
        );
        assert!(text.contains("v raw JSON"), "{text}");
        a.on_key(key('v'), now);
        let text = render(&a, 110, 24);
        assert!(text.contains("v summary"), "{text}");
        assert!(text.contains("\"Id\": \"abc\""), "{text}");
    }
}
