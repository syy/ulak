//! What floats over the dashboard: notices, dialogs and help.
//!
//! `app.rs` (notices, tasks, help), `dialog.rs` and `ports.rs` keep
//! what these show. Everything under a dialog is faded (`fade`), so the
//! dialog is the one thing that reads as live, except the footer, which
//! names its keys. Every button is a key: its rectangle goes into
//! `Hits::keys` with the key it names, so a click is the same keypress
//! through the same path.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, Hits, TaskView, Tone};
use crate::cells::{fit, forward_target, pad_line, wrap, wrap_words};
use crate::dialog::{Overlay, Ports, Prompt};
use crate::theme::{ACCENT, BAD, BUSY, GOOD, SPINNER, bold, dim, key_style, under_cursor};

pub(crate) fn toasts(f: &mut Frame, area: Rect, app: &App) {
    if app.overlay != Overlay::None {
        return;
    }
    let mut y = area.bottom();
    for t in app.toasts.iter().rev().take(3) {
        let (icon, color) = match t.tone {
            Tone::Good => ("✓", GOOD),
            Tone::Bad => ("!", BAD),
            Tone::Note => ("•", ACCENT),
        };
        let max = (area.width as usize).saturating_sub(4).min(90);
        let text = fit(&t.text, max.saturating_sub(4));
        let text = text.trim_end().to_string();
        let w = (text.width() + 4) as u16;
        if y <= area.y + 1 {
            break;
        }
        y -= 1;
        let r = Rect::new(area.right().saturating_sub(w + 1), y, w, 1);
        f.render_widget(Clear, r);
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    format!(" {icon} "),
                    Style::new()
                        .fg(Color::Black)
                        .bg(color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{text} "),
                    Style::new().fg(Color::White).bg(Color::Black),
                ),
            ])),
            r,
        );
    }
}

/// Everything already drawn, faded, so the dialog on top is the one thing
/// that reads as live. The footer stays bright, since it names the
/// dialog's keys, and the filter prompt keeps the list bright: the list is
/// what it is filtering.
fn fade(f: &mut Frame, area: Rect) {
    let buf = f.buffer_mut();
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.fg = Color::Indexed(240);
                if cell.bg != Color::Reset {
                    cell.bg = Color::Indexed(236);
                }
                cell.modifier = Modifier::empty();
            }
        }
    }
}

pub(crate) fn overlay(f: &mut Frame, area: Rect, app: &App, hits: &mut Hits) {
    if !matches!(app.overlay, Overlay::None | Overlay::Input(_)) {
        fade(
            f,
            Rect {
                height: area.height.saturating_sub(1),
                ..area
            },
        );
    }
    match &app.overlay {
        Overlay::None => {}
        Overlay::Help { scroll } => help(f, area, *scroll),
        Overlay::Confirm(c) => {
            let width = (area.width.saturating_sub(4)).min(64);
            let inner = width.saturating_sub(4) as usize;
            let question = wrap_words(&c.question, inner);
            let text_lines = question.len() as u16;
            let r = centered(area, width, text_lines + 5);
            f.render_widget(Clear, r);
            hits.dialog = Some(r);
            let button = |label: &str, on: bool, danger: bool| {
                let style = match (on, danger) {
                    (true, true) => Style::new()
                        .fg(Color::White)
                        .bg(BAD)
                        .add_modifier(Modifier::BOLD),
                    (true, false) => Style::new()
                        .fg(Color::Black)
                        .bg(ACCENT)
                        .add_modifier(Modifier::BOLD),
                    (false, _) => Style::new().fg(Color::Gray),
                };
                Span::styled(format!(" {label} "), style)
            };
            let mut lines: Vec<Line> = question.into_iter().map(Line::raw).collect();
            lines.push(Line::raw(""));
            lines.push(
                Line::from(vec![
                    button("No", !c.yes, false),
                    Span::raw("   "),
                    button("Yes", c.yes, true),
                ])
                .alignment(ratatui::layout::Alignment::Center),
            );
            let block = Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(Style::new().fg(BUSY))
                .title(Span::styled(" Are you sure? ", bold()))
                .padding(ratatui::widgets::Padding::horizontal(1));
            // The buttons' line is centred the way Paragraph centres it.
            let inner = block.inner(r);
            let row = inner.y + text_lines + 1;
            let x = inner.x + inner.width.saturating_sub(12) / 2;
            hits.keys.push((Rect::new(x, row, 4, 1), "n".into()));
            hits.keys.push((Rect::new(x + 7, row, 5, 1), "y".into()));
            f.render_widget(Paragraph::new(lines).block(block), r);
        }
        Overlay::Input(input) => {
            let r = Rect::new(area.x, area.bottom().saturating_sub(2), area.width, 1);
            let (label, hint) = match input.prompt {
                Prompt::Filter => ("/", "filter by name, image, project, status"),
                Prompt::Search => ("/", "search"),
                Prompt::Command => (":", "ulak docker"),
            };
            f.render_widget(Clear, r);
            let mut spans = vec![
                Span::styled(
                    format!(" {label} "),
                    Style::new()
                        .fg(Color::Black)
                        .bg(ACCENT)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!(" {hint} "), dim()),
                Span::raw(input.text.clone()),
                Span::styled("▏", Style::new().fg(ACCENT)),
            ];
            if input.prompt == Prompt::Command && input.text.is_empty() {
                spans.push(Span::styled(
                    "e.g. compose pull · image ls · system df",
                    dim(),
                ));
            }
            f.render_widget(Paragraph::new(Line::from(spans)), r);
        }
        Overlay::Tasks { selected, scroll } => tasks(f, area, app, *selected, *scroll, hits),
        Overlay::Leaving { .. } => leaving(f, area, app, hits),
        Overlay::Ports(list) => ports(f, area, app, list, hits),
        Overlay::Servers { selected } => {
            let servers = app.servers();
            let height = (servers.len() as u16 + 4).min(area.height.saturating_sub(2));
            let r = centered(area, 50.min(area.width.saturating_sub(2)), height);
            f.render_widget(Clear, r);
            hits.dialog = Some(r);
            hits.picks = Some((
                Rect::new(
                    r.x + 1,
                    r.y + 1,
                    r.width.saturating_sub(2),
                    height.saturating_sub(2),
                ),
                0,
            ));
            let lines: Vec<Line> = servers
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let mut spans = vec![
                        Span::raw(if *s == app.dest { " ● " } else { "   " }),
                        Span::raw(s.clone()),
                    ];
                    if app.here.as_ref().is_some_and(|h| h.dest == *s) {
                        spans.push(Span::styled("  this project", Style::new().fg(ACCENT)));
                    }
                    let n = app
                        .local
                        .catalog
                        .iter()
                        .filter(|(_, d)| d.destination == *s)
                        .count();
                    if n > 0 {
                        spans.push(Span::styled(format!("  {n} stack(s)"), dim()));
                    }
                    let line = Line::from(spans);
                    if i == *selected {
                        under_cursor(line)
                    } else {
                        line
                    }
                })
                .collect();
            f.render_widget(
                Paragraph::new(lines).block(
                    Block::bordered()
                        .border_type(BorderType::Rounded)
                        .border_style(Style::new().fg(ACCENT))
                        .title(Span::styled(" Servers ", bold())),
                ),
                r,
            );
        }
    }
}

/// Every port Ulak forwards for a stack, or one service of it, numbered
/// for `1`–`9`, each with the reason it would not answer when there is
/// one: the list `o` opens when there is more than one way to go.
fn ports(f: &mut Frame, area: Rect, app: &App, list: &Ports, hits: &mut Hits) {
    let (stack, service, selected) = (list.stack.as_str(), list.service.as_str(), list.selected);
    let forwards = app.forwards(stack, service);
    let name = app
        .local
        .catalog
        .iter()
        .find(|(id, _)| id == stack)
        .map(|(_, d)| d.identity.clone())
        .unwrap_or_default();
    let title = if service.is_empty() {
        format!(" Ports · {name} ")
    } else {
        format!(" Ports · {name} · {service} ")
    };
    let words: Vec<String> = forwards
        .iter()
        .map(|fw| format!("localhost:{}", fw.port))
        .collect();
    let targets: Vec<String> = forwards
        .iter()
        .map(|fw| forward_target(&fw.service, fw.remote_port))
        .collect();
    let port_w = words.iter().map(|w| w.width()).max().unwrap_or(0);
    let service_w = targets.iter().map(|t| t.width()).max().unwrap_or(0).min(24);
    let mut lines: Vec<Line> = forwards
        .iter()
        .zip(words.iter().zip(&targets))
        .enumerate()
        .map(|(i, (fw, (word, target)))| {
            let (note, tone) = if !fw.open {
                (
                    format!(
                        "not tunneled: something here holds it (lsof -i :{})",
                        fw.port
                    ),
                    Style::new().fg(BAD),
                )
            } else if fw.running == Some(false) {
                ("no container is running for it".to_string(), dim())
            } else {
                (String::new(), Style::new())
            };
            Line::from(vec![
                Span::styled(
                    if i < 9 {
                        format!(" {} ", i + 1)
                    } else {
                        "   ".to_string()
                    },
                    key_style(),
                ),
                Span::styled(
                    fit(word, port_w),
                    if fw.open {
                        Style::new().fg(ACCENT)
                    } else {
                        dim()
                    },
                ),
                Span::raw("  "),
                Span::raw(fit(target, service_w)),
                Span::raw("  "),
                Span::styled(note, tone),
            ])
        })
        .collect();
    if lines.is_empty() {
        lines.push(Line::styled(" Nothing is forwarded now.", dim()));
    }
    let widest = lines.iter().map(Line::width).max().unwrap_or(0);
    let width = (widest.max(title.width() + 2) as u16 + 3).min(area.width.saturating_sub(2));
    // Padded to the frame, so the cursor's highlight spans the row.
    let inner = width.saturating_sub(2) as usize;
    let lines: Vec<Line> = lines
        .into_iter()
        .enumerate()
        .map(|(i, line)| {
            let style = line.style;
            let line = pad_line(line.spans, inner).style(style);
            if i == selected && !forwards.is_empty() {
                under_cursor(line)
            } else {
                line
            }
        })
        .collect();
    let height = (lines.len() as u16 + 2).min(area.height.saturating_sub(2));
    let visible = height.saturating_sub(2) as usize;
    let first = (selected + 1).saturating_sub(visible);
    let r = centered(area, width, height);
    f.render_widget(Clear, r);
    hits.dialog = Some(r);
    hits.picks = Some((
        Rect::new(r.x + 1, r.y + 1, r.width.saturating_sub(2), visible as u16),
        first,
    ));
    let lines: Vec<Line> = lines.into_iter().skip(first).collect();
    f.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(Style::new().fg(ACCENT))
                .title(Span::styled(title, bold())),
        ),
        r,
    );
}

/// Quitting while tasks stop: what is being waited for, and the way out.
fn leaving(f: &mut Frame, area: Rect, app: &App, hits: &mut Hits) {
    const SHOWN: usize = 4;
    let running: Vec<&TaskView> = app.tasks.iter().filter(|t| t.running()).collect();
    let width = (area.width.saturating_sub(4)).min(64);
    let inner = width.saturating_sub(4) as usize;
    let (count, them) = match running.len() {
        1 => ("1 task".to_string(), "it"),
        n => (format!("{n} tasks"), "them"),
    };
    let said = format!(
        "Stopping {count}, and waiting up to {}s for {them} to finish.",
        crate::app::LEAVE_GRACE.as_secs()
    );
    let mut lines: Vec<Line> = wrap_words(&said, inner)
        .into_iter()
        .map(Line::raw)
        .collect();
    lines.push(Line::raw(""));
    let spin = SPINNER[(app.frame as usize) % SPINNER.len()];
    for t in running.iter().take(SHOWN) {
        lines.push(Line::from(vec![
            Span::styled(format!("{spin} "), Style::new().fg(BUSY)),
            Span::raw(fit(&t.title, inner.saturating_sub(2))),
        ]));
    }
    if running.len() > SHOWN {
        lines.push(Line::styled(
            format!("  … and {} more", running.len() - SHOWN),
            dim(),
        ));
    }
    lines.push(Line::raw(""));
    let rest = " leave now, killing what is left";
    lines.push(
        Line::from(vec![
            Span::styled(" q ", key_style()),
            Span::styled(rest, Style::new().fg(Color::Gray)),
        ])
        .alignment(ratatui::layout::Alignment::Center),
    );
    let r = centered(area, width, lines.len() as u16 + 2);
    f.render_widget(Clear, r);
    hits.dialog = Some(r);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(BUSY))
        .title(Span::styled(" Quitting ", bold()))
        .padding(ratatui::widgets::Padding::horizontal(1));
    // The button's line is centred the way Paragraph centres it: half
    // the width less half the line, which for an odd line is not the
    // same column as half of what is left.
    let body = block.inner(r);
    let button = 3 + rest.width() as u16;
    let x = body.x + (body.width / 2).saturating_sub(button / 2);
    let row = body.y + lines.len() as u16 - 1;
    hits.keys
        .push((Rect::new(x, row, button.min(body.width), 1), "q".into()));
    f.render_widget(Paragraph::new(lines).block(block), r);
}

fn tasks(
    f: &mut Frame,
    area: Rect,
    app: &App,
    selected_task: usize,
    scroll: usize,
    hits: &mut Hits,
) {
    let r = centered(
        area,
        area.width.saturating_sub(6).min(120),
        area.height.saturating_sub(4),
    );
    f.render_widget(Clear, r);
    hits.dialog = Some(r);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(Span::styled(" Tasks ", bold()));
    let inner = block.inner(r);
    f.render_widget(block, r);
    if app.tasks.is_empty() {
        f.render_widget(
            Paragraph::new(Line::styled(" Nothing has run yet.", dim())),
            inner,
        );
        return;
    }
    let list_h = (app.tasks.len() as u16).min(inner.height / 3).max(1);
    let [list, sep, out] = Layout::vertical([
        Constraint::Length(list_h),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(inner);
    let first = selected_task.saturating_sub(list_h as usize - 1);
    hits.picks = Some((list, first));
    let lines: Vec<Line> = app
        .tasks
        .iter()
        .enumerate()
        .skip(first)
        .take(list_h as usize)
        .map(|(i, t)| {
            let (icon, color) = if t.running() {
                (SPINNER[(app.frame as usize) % SPINNER.len()], BUSY)
            } else if t.failed() {
                ("✗", BAD)
            } else {
                ("✓", GOOD)
            };
            let took = match t.done {
                Some((_, at)) => at.duration_since(t.started),
                None => std::time::Duration::ZERO,
            };
            let mut spans = vec![
                Span::styled(format!(" {icon} "), Style::new().fg(color)),
                Span::raw(t.title.clone()),
            ];
            match t.done {
                Some((code, _)) => spans.push(Span::styled(
                    format!(
                        "  {:.1}s{}",
                        took.as_secs_f64(),
                        match code {
                            Some(0) => String::new(),
                            Some(c) => format!(" · exit {c}"),
                            None => " · stopped".into(),
                        }
                    ),
                    dim(),
                )),
                None => spans.push(Span::styled("  running", Style::new().fg(BUSY))),
            }
            let line = pad_line(spans, list.width as usize);
            if i == selected_task {
                under_cursor(line)
            } else {
                line
            }
        })
        .collect();
    f.render_widget(Paragraph::new(lines), list);
    f.render_widget(
        Paragraph::new(Line::styled("─".repeat(sep.width as usize), dim())),
        sep,
    );
    if let Some(t) = app.tasks.get(selected_task) {
        let height = out.height as usize;
        let width = out.width.saturating_sub(1) as usize;
        let total = t.lines.len();
        let end = total.saturating_sub(scroll.min(total));
        // Long lines wrap, filled from the newest upward like a log.
        let mut lines: Vec<Line> = Vec::new();
        let mut i = end;
        while i > 0 && lines.len() < height {
            i -= 1;
            let mut pieces = wrap(Line::raw(t.lines[i].clone()), width.saturating_sub(1));
            while let Some(piece) = pieces.pop() {
                if lines.len() >= height {
                    break;
                }
                let mut spans = vec![Span::raw(" ")];
                spans.extend(piece.spans);
                lines.push(Line::from(spans));
            }
        }
        lines.reverse();
        let lines = if lines.is_empty() {
            vec![Line::styled(
                if t.running() {
                    " (no output yet)"
                } else {
                    " (no output)"
                },
                dim(),
            )]
        } else {
            lines
        };
        f.render_widget(Paragraph::new(lines), out);
    }
}

/// Every key, by where it applies. `help` lays these out; the test at the
/// bottom keeps the list honest.
const HELP: &[(&str, &[(&str, &str)])] = &[
    (
        "Everywhere",
        &[
            ("tab ← → 1-5", "switch tab"),
            ("↑↓ j k", "move · PgUp PgDn g G jump"),
            ("/", "filter the list"),
            (":", "run any ulak docker command"),
            ("T", "tasks and their output"),
            ("@", "switch server"),
            ("I", "install or restart the service (asks)"),
            ("ctrl-r", "refresh now; the service looks too"),
            ("q esc", "back, or quit"),
        ],
    ),
    (
        "Containers",
        &[
            ("⏎ l", "logs (on a stack: all of them)"),
            ("e", "shell inside (bash, else sh)"),
            ("s · r", "stop / start · restart"),
            ("p · K", "pause / resume · kill"),
            ("d", "delete (asks first)"),
            ("o", "open its port, or pick one of several"),
            ("i · y", "inspect (v: raw JSON) · copy id"),
            ("a", "show / hide stopped"),
            ("P", "delete every stopped one (asks)"),
        ],
    ),
    (
        "Stacks",
        &[
            ("u · B", "compose up -d · with --build"),
            ("D", "compose down (asks first)"),
            ("S · p", "sync files now · compose pull"),
            ("c · L", "doctor · service log (Ulak tab)"),
            ("⏎ space", "fold / unfold"),
        ],
    ),
    (
        "Images · Volumes · Networks",
        &[
            ("⏎ i", "inspect"),
            ("p", "pull image"),
            ("d", "delete (asks first)"),
            ("P", "prune unused (asks first)"),
            ("B", "prune the build cache (Images)"),
        ],
    ),
    (
        "Logs",
        &[
            ("f", "follow / pause"),
            ("/ n N", "search · older / newer match"),
            ("w · t", "wrap · timestamps"),
            ("c", "clear the view"),
        ],
    ),
];

const HELP_KEY: usize = 12;

/// One column of help: key, description and the frame around them.
const HELP_COLUMN: usize = 52;

fn help_section(title: &str, keys: &[(&str, &str)]) -> Vec<Line<'static>> {
    let mut lines = vec![Line::styled(
        format!(" {title}"),
        Style::new().fg(ACCENT).add_modifier(Modifier::BOLD),
    )];
    for (k, what) in keys {
        lines.push(Line::from(vec![
            Span::styled(format!("   {}", fit(k, HELP_KEY)), key_style()),
            Span::raw((*what).to_string()),
        ]));
    }
    lines.push(Line::raw(""));
    lines
}

fn help(f: &mut Frame, area: Rect, scroll: usize) {
    let notes = vec![
        Line::styled(" Destructive actions always ask; No is the default.", dim()),
        Line::styled(" Click a tab, a row or a key in the bottom line.", dim()),
        Line::styled(" Shift-drag (⌥-drag on a Mac) selects text.", dim()),
        Line::styled(" Ideas and bugs: github.com/syy/ulak/issues", dim()),
    ];
    let sections: Vec<Vec<Line>> = HELP.iter().map(|(t, k)| help_section(t, k)).collect();
    let total: usize = sections.iter().map(Vec::len).sum::<usize>() + notes.len();
    let room = area.height.saturating_sub(4) as usize;
    let two = total > room && area.width as usize >= 2 * HELP_COLUMN + 4;
    let block = |hint: Option<String>| {
        let mut b = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(ACCENT))
            .title(Span::styled(" ulak ui — keys ", bold()));
        if let Some(hint) = hint {
            b = b.title_bottom(
                Line::styled(hint, dim()).alignment(ratatui::layout::Alignment::Right),
            );
        }
        b
    };
    if two {
        // Fill the left column first, splitting between sections.
        let half = total.div_ceil(2);
        let (mut left, mut right): (Vec<Line>, Vec<Line>) = (Vec::new(), Vec::new());
        for section in sections {
            if left.len() + section.len() <= half || left.is_empty() {
                left.extend(section);
            } else {
                right.extend(section);
            }
        }
        right.extend(notes);
        let height = (left.len().max(right.len()) as u16 + 2).min(area.height);
        let r = centered(area, (2 * HELP_COLUMN + 2) as u16, height);
        f.render_widget(Clear, r);
        let inner = block(None).inner(r);
        f.render_widget(block(None), r);
        let [l, rr] = Layout::horizontal([Constraint::Fill(1), Constraint::Fill(1)]).areas(inner);
        f.render_widget(Paragraph::new(left), l);
        f.render_widget(Paragraph::new(right), rr);
        return;
    }
    let mut lines: Vec<Line> = sections.into_iter().flatten().collect();
    lines.extend(notes);
    let height = (lines.len() as u16 + 2).min(area.height.saturating_sub(2));
    let visible = height.saturating_sub(2) as usize;
    let max = lines.len().saturating_sub(visible);
    let first = scroll.min(max);
    let hint = (max > 0).then(|| format!(" ↑↓ {}/{} ", first + visible, lines.len()));
    let r = centered(
        area,
        (HELP_COLUMN as u16 + 2).min(area.width.saturating_sub(2)),
        height,
    );
    f.render_widget(Clear, r);
    f.render_widget(
        Paragraph::new(lines)
            .scroll((first as u16, 0))
            .block(block(hint)),
        r,
    );
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}
