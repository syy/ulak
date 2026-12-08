//! The dashboard's palette, and the styles and scrollbar every screen
//! shares.
//!
//! Named colours, so the dashboard follows the terminal's theme instead
//! of fighting it. The cursor row is the exception: a fixed grey
//! (`cursor`), because the palette's own "dark grey" washes out
//! coloured text on some themes.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState};

use crate::engine::Tone as Dot;

pub(crate) const ACCENT: Color = Color::Cyan;

pub(crate) const GOOD: Color = Color::Green;

pub(crate) const BAD: Color = Color::Red;

pub(crate) const BUSY: Color = Color::Yellow;

pub(crate) const MUTED: Color = Color::DarkGray;

pub(crate) const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Colours for the containers of a stack log view, in order.
pub(crate) const SOURCES: &[Color] = &[
    Color::Cyan,
    Color::Magenta,
    Color::Yellow,
    Color::Green,
    Color::Blue,
    Color::LightRed,
    Color::LightCyan,
    Color::LightMagenta,
];

pub(crate) fn dim() -> Style {
    Style::new().fg(MUTED)
}

pub(crate) fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

/// A fixed grey rather than the palette's "dark grey", which some themes
/// make so light that coloured text on the cursor row washes out.
fn cursor() -> Style {
    Style::new()
        .fg(Color::White)
        .bg(Color::Indexed(238))
        .add_modifier(Modifier::BOLD)
}

/// The cursor's row: highlighted, with quiet text lifted so it stays
/// readable on the highlight.
pub(crate) fn under_cursor(line: Line<'static>) -> Line<'static> {
    let spans = line
        .spans
        .into_iter()
        .map(|mut span| {
            if span.style.fg == Some(MUTED) {
                span.style.fg = Some(Color::Gray);
            }
            span
        })
        .collect::<Vec<_>>();
    Line::from(spans).patch_style(cursor())
}

pub(crate) fn key_style() -> Style {
    Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
}

fn dot_style(tone: Dot) -> Style {
    Style::new().fg(match tone {
        Dot::Good => GOOD,
        Dot::Busy => BUSY,
        Dot::Bad => BAD,
        Dot::Idle => MUTED,
    })
}

pub(crate) fn dot(tone: Dot) -> Span<'static> {
    let symbol = match tone {
        Dot::Idle => "○ ",
        _ => "● ",
    };
    Span::styled(symbol, dot_style(tone))
}

pub(crate) fn scrollbar(f: &mut Frame, area: Rect, len: usize, first: usize) {
    if len <= area.height as usize {
        return;
    }
    let mut state = ScrollbarState::new(len.saturating_sub(area.height as usize)).position(first);
    f.render_stateful_widget(
        Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .thumb_symbol("┃")
            .thumb_style(Style::new().fg(ACCENT))
            .track_style(dim()),
        area,
        &mut state,
    );
}
