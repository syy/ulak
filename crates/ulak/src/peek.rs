//! The preview under a list: what the selected row is, in a few lines.
//!
//! Drawn below the list on a screen tall enough for both. One box per
//! kind of row, a labelled fact per line (`field`); a value too long for
//! the box ends in `…` instead of being cut mid-word.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph};

use crate::app::{App, Row};
use crate::cells::{
    ago, fit_tail, forward_target, pad_line, short_name, short_ports, spark, words_fitting,
};
use crate::theme::{ACCENT, BAD, BUSY, GOOD, bold, dim, dot};
use crate::view::group_summary;

/// One `[forward] reverse` tunnel on a stack's preview: the server's port
/// first, the way `ulak status` lists it.
fn reverse_word(r: &crate::intent::ReverseState) -> String {
    format!(
        "server:{}→localhost:{}{}",
        r.remote_port,
        r.local_port,
        if r.open { "" } else { " (refused)" }
    )
}

pub(crate) fn preview(f: &mut Frame, area: Rect, app: &App) {
    let Some(row) = app.selected() else {
        return;
    };
    let width = area.width.saturating_sub(2) as usize;
    let (title, lines) = preview_lines(app, row, width);
    // A value too long for the box ends in "…" instead of being cut mid-word.
    let lines: Vec<Line> = lines
        .into_iter()
        .map(|line| {
            let style = line.style;
            pad_line(line.spans, width).style(style)
        })
        .collect();
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(dim())
        .title(Span::styled(format!(" {title} "), bold()));
    f.render_widget(Paragraph::new(lines).block(block), area);
}

/// The files the service holds as sync conflicts, as many as fit and the
/// rest counted. The note names a few in a sentence; this is the list a
/// user goes looking for. No line at all when nothing is held.
fn conflicts_line(conflicts: &[String], width: usize) -> Option<Line<'static>> {
    if conflicts.is_empty() {
        return None;
    }
    let (shown, rest) = words_fitting(conflicts, "  ", width.saturating_sub(10));
    let mut l = vec![
        Span::styled(format!(" {:<8} ", "conflict"), Style::new().fg(BAD)),
        Span::raw(shown),
    ];
    if rest > 0 {
        l.push(Span::styled(format!("  +{rest}"), dim()));
    }
    Some(Line::from(l))
}

fn field(name: &str, value: impl Into<Span<'static>>) -> Vec<Span<'static>> {
    vec![Span::styled(format!(" {name:<8} "), dim()), value.into()]
}

fn preview_lines(app: &App, row: Row, width: usize) -> (String, Vec<Line<'static>>) {
    match row {
        Row::Container(i) => {
            let c = &app.containers[i];
            let mut lines = Vec::new();
            let mut first = field("state", dot(c.tone()));
            first.push(Span::raw(format!("{} · {}", c.state, c.status)));
            lines.push(Line::from(first));
            let mut image = field("image", Span::raw(c.image.clone()));
            image.push(Span::styled(format!("   id {}", c.short_id()), dim()));
            lines.push(Line::from(image));
            let home = app.ports_home(&c.project, &c.service);
            let ports = if home.is_empty() {
                Span::raw(if c.ports.is_empty() {
                    "none published".to_string()
                } else {
                    short_ports(&c.ports)
                })
            } else {
                Span::styled(
                    format!(
                        "{}   (server: {})",
                        home.iter()
                            .map(|p| format!("localhost:{p}"))
                            .collect::<Vec<_>>()
                            .join(" "),
                        short_ports(&c.ports)
                    ),
                    Style::new().fg(ACCENT),
                )
            };
            lines.push(Line::from(field("ports", ports)));
            match app.history(c).filter(|_| c.running()) {
                Some(h) => {
                    let cpu: Vec<f64> = h.cpu.iter().rev().take(24).rev().copied().collect();
                    let mem: Vec<f64> = h.mem.iter().rev().take(24).rev().copied().collect();
                    let mut l = field(
                        "cpu",
                        Span::styled(spark(&cpu, 5.0), Style::new().fg(ACCENT)),
                    );
                    l.push(Span::raw(format!(" {:.1}%", h.last.cpu)));
                    l.push(Span::styled("   mem ", dim()));
                    l.push(Span::styled(
                        spark(&mem, 5.0),
                        Style::new().fg(Color::Magenta),
                    ));
                    l.push(Span::raw(format!(
                        " {} ({:.1}%)",
                        h.last.mem_usage, h.last.mem
                    )));
                    lines.push(Line::from(l));
                    let mut l = field("net", Span::raw(h.last.net_io.clone()));
                    l.push(Span::styled("   disk ", dim()));
                    l.push(Span::raw(h.last.block_io.clone()));
                    l.push(Span::styled("   pids ", dim()));
                    l.push(Span::raw(h.last.pids.clone()));
                    lines.push(Line::from(l));
                }
                None => lines.push(Line::from(field(
                    "command",
                    Span::styled(c.command.clone(), dim()),
                ))),
            }
            let mut last = field("networks", Span::raw(c.networks.clone()));
            if !c.project.is_empty() {
                last.push(Span::styled(
                    format!("   compose {}/{}", c.project, c.service),
                    dim(),
                ));
            }
            lines.push(Line::from(last));
            (c.name.clone(), lines)
        }
        Row::Group(g) | Row::Empty(g) => {
            let group = &app.groups[g];
            let mut lines = vec![Line::from({
                let mut l = field("stack", Span::raw(String::new()));
                l.extend(group_summary(app, group, width.saturating_sub(10)));
                l
            })];
            if group.current
                && let Some(h) = &app.here
            {
                lines.push(Line::from(field(
                    "local",
                    Span::raw(fit_tail(&h.local_dir, width.saturating_sub(10))),
                )));
                lines.push(Line::from(field(
                    "compose",
                    Span::raw(if h.compose.is_empty() {
                        "(discovered)".into()
                    } else {
                        h.compose.clone()
                    }),
                )));
                lines.push(Line::from(field(
                    "remote",
                    Span::raw(fit_tail(&h.remote_dir, width.saturating_sub(10))),
                )));
            }
            if let Some(st) = app
                .stack_status(&group.key)
                .filter(|_| group.declared.as_ref().is_some_and(|d| d.live))
            {
                let mut l = field(
                    "sync",
                    Span::raw(if st.last_sync_unix > 0 {
                        format!("{} ago", ago(app.clock, st.last_sync_unix))
                    } else {
                        "not yet".into()
                    }),
                );
                if st.pulled_total > 0 {
                    l.push(Span::styled(
                        format!(" · {} file(s) came back", st.pulled_total),
                        dim(),
                    ));
                }
                lines.push(Line::from(l));
                for t in st.tunnels.iter().filter(|t| !t.open) {
                    lines.push(Line::styled(
                        format!(" {:<8} {} not tunneled ({}) — something on this machine holds it: lsof -i :{}", "port", t.port, forward_target(&t.service, t.remote_port), t.port),
                        Style::new().fg(BAD),
                    ));
                }
                if !st.reverse.is_empty() {
                    let words: Vec<String> = st.reverse.iter().map(reverse_word).collect();
                    let (shown, rest) = words_fitting(&words, "  ", width.saturating_sub(10));
                    let mut l = field("reverse", Span::raw(shown));
                    if rest > 0 {
                        l.push(Span::styled(format!("  +{rest}"), dim()));
                    }
                    lines.push(if st.reverse.iter().all(|r| r.open) {
                        Line::from(l)
                    } else {
                        Line::from(l).style(Style::new().fg(BAD))
                    });
                }
                if let Some(note) = &st.note {
                    lines.push(Line::styled(
                        format!(" {:<8} {note}", "note"),
                        Style::new().fg(BUSY),
                    ));
                }
                lines.extend(conflicts_line(&st.conflicts, width));
            }
            if group.driver.is_none() && !group.key.is_empty() {
                lines.push(Line::styled(
                    " not started from this machine — container verbs only (s r d, logs)",
                    dim(),
                ));
            }
            (group.title().to_string(), lines)
        }
        Row::Image(i) => {
            let image = &app.images[i];
            let users: Vec<String> = app
                .containers
                .iter()
                .filter(|c| c.uses(image))
                .map(|c| c.name.clone())
                .collect();
            let lines = vec![
                Line::from(field("id", Span::raw(image.id.clone()))),
                Line::from(field(
                    "created",
                    Span::raw(format!("{} ({})", image.created_since, image.created_at)),
                )),
                Line::from(field("size", Span::raw(image.size.clone()))),
                Line::from(field(
                    "used by",
                    Span::raw(if users.is_empty() {
                        "no container".into()
                    } else {
                        users.join(", ")
                    }),
                )),
            ];
            (image.reference(), lines)
        }
        Row::Volume(i) => {
            let v = &app.volumes[i];
            let lines = vec![
                Line::from(field(
                    "driver",
                    Span::raw(format!("{} · {}", v.driver, v.scope)),
                )),
                Line::from(field("path", Span::raw(v.mountpoint.clone()))),
                Line::from(field(
                    "project",
                    Span::raw(if v.project.is_empty() {
                        "—".into()
                    } else {
                        v.project.clone()
                    }),
                )),
                Line::from(field(
                    "in use",
                    if v.unused {
                        Span::styled("no container uses it", dim())
                    } else {
                        Span::styled("yes", Style::new().fg(GOOD))
                    },
                )),
            ];
            (v.name.clone(), lines)
        }
        Row::Network(i) => {
            let n = &app.networks[i];
            let users: Vec<String> = app
                .containers
                .iter()
                .filter(|c| c.on_network(&n.name))
                .map(short_name)
                .collect();
            let lines = vec![
                Line::from(field("id", Span::raw(n.id.clone()))),
                Line::from(field(
                    "driver",
                    Span::raw(format!(
                        "{} · {} · internal {}",
                        n.driver, n.scope, n.internal
                    )),
                )),
                Line::from(field("created", Span::raw(n.created.clone()))),
                Line::from(field(
                    "members",
                    Span::raw(if users.is_empty() {
                        "none".into()
                    } else {
                        users.join(", ")
                    }),
                )),
            ];
            (n.name.clone(), lines)
        }
        Row::Here | Row::Stack(_) => stack_preview(app, row, width),
    }
}

pub(crate) fn stack_preview(app: &App, row: Row, width: usize) -> (String, Vec<Line<'static>>) {
    let (identity, dest, cwd) = match row {
        Row::Here => match &app.here {
            Some(h) => (h.identity.clone(), h.dest.clone(), h.local_dir.clone()),
            None => return (String::new(), Vec::new()),
        },
        Row::Stack(i) => match app.local.catalog.get(i) {
            Some((_, d)) => (d.identity.clone(), d.destination.clone(), d.cwd.clone()),
            None => return (String::new(), Vec::new()),
        },
        _ => return (String::new(), Vec::new()),
    };
    let id = crate::intent::stack_id(&dest, &identity);
    let mut lines = vec![
        // The end of a path names the project; keep that when it is long.
        Line::from(field(
            "from",
            Span::raw(fit_tail(&cwd, width.saturating_sub(10))),
        )),
        Line::from(field("server", Span::raw(dest.clone()))),
    ];
    if let Some((_, st)) = app.local.statuses.iter().find(|(sid, _)| *sid == id) {
        let link = if app.local.service_running {
            Span::raw(st.connection.clone())
        } else {
            Span::styled("no service running", Style::new().fg(BAD))
        };
        let mut l = field("link", link);
        if st.last_sync_unix > 0 {
            l.push(Span::styled(
                format!(" · synced {} ago", ago(app.clock, st.last_sync_unix)),
                dim(),
            ));
        }
        lines.push(Line::from(l));
        let tunnels: Vec<String> = app
            .forwards(&id, "")
            .iter()
            .map(|t| {
                format!(
                    "localhost:{}→{}{}",
                    t.port,
                    forward_target(&t.service, t.remote_port),
                    if t.open { "" } else { " (not tunneled)" }
                )
            })
            .collect();
        if !tunnels.is_empty() {
            let (shown, rest) = words_fitting(&tunnels, "  ", width.saturating_sub(10));
            let mut l = field("tunnels", Span::raw(shown));
            if rest > 0 {
                l.push(Span::styled(format!("  +{rest}"), dim()));
            }
            lines.push(Line::from(l));
        }
        let reverse: Vec<String> = app.reverses(&id).iter().map(reverse_word).collect();
        if !reverse.is_empty() {
            let (shown, rest) = words_fitting(&reverse, "  ", width.saturating_sub(10));
            let mut l = field("reverse", Span::raw(shown));
            if rest > 0 {
                l.push(Span::styled(format!("  +{rest}"), dim()));
            }
            lines.push(Line::from(l));
        }
        if let Some(note) = &st.note {
            lines.push(Line::styled(
                format!(" {:<8} {note}", "note"),
                Style::new().fg(BUSY),
            ));
        }
        lines.extend(conflicts_line(&st.conflicts, width));
    }
    if dest != app.dest {
        lines.push(Line::styled(
            " ⏎ switches the dashboard to that server",
            dim(),
        ));
    }
    (identity, lines)
}
