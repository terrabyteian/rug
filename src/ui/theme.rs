use crate::task::TaskStatus;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

// Pair foregrounds and backgrounds on painted surfaces. The list and task
// output keep the terminal's own background and ANSI palette.
const SURFACE: Color = Color::Indexed(234);
const MINT: Color = Color::Indexed(80);
pub const CURSOR_BG: Color = Color::Indexed(236);
pub const ACCENT: Color = Color::Cyan;

pub const MUTED: Color = Color::DarkGray;
pub const MARK: Color = Color::Yellow;
pub const OK: Color = Color::Green;
pub const ERR: Color = Color::Red;
pub const WARN: Color = Color::Magenta;

pub fn bar() -> Style {
    Style::default().bg(SURFACE).fg(Color::Indexed(252))
}

pub fn badge() -> Style {
    title().bg(MINT).fg(SURFACE)
}

/// Something waits for the user. Louder than `badge`, which only labels.
pub fn notice() -> Style {
    title().bg(Color::Indexed(220)).fg(SURFACE)
}

/// A search match in the output pane. Both colours are set because the text
/// under it can have any of its own.
pub fn search_match() -> Style {
    Style::default()
        .bg(Color::Indexed(58))
        .fg(Color::Indexed(255))
}

/// The match `n` / `N` last went to.
pub fn search_current() -> Style {
    notice()
}

pub fn bar_key() -> Style {
    title().fg(MINT)
}

pub fn bar_detail() -> Style {
    Style::default().fg(Color::Indexed(248))
}

/// Cursor bar drawn to the left of the highlighted row.
pub const CURSOR_BAR: &str = "▍";

/// Application title style: accent, bold.
pub fn app_title() -> Style {
    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
}

/// Generic bold title style.
pub fn title() -> Style {
    Style::default().add_modifier(Modifier::BOLD)
}

/// Muted (secondary) text.
pub fn muted() -> Style {
    Style::default().fg(MUTED)
}

/// Highlighted-row background (used on borderless list rows).
pub fn row_cursor() -> Style {
    title().bg(CURSOR_BG).fg(Color::Indexed(255))
}

/// Lift dim ANSI foregrounds over the cursor fill. This must be idempotent
/// because a row can already contain bright colours.
pub(crate) fn lift_color(c: Color) -> Color {
    match c {
        Color::DarkGray => Color::Gray,
        Color::Black => Color::White,
        Color::Blue => Color::LightBlue,
        Color::Red => Color::LightRed,
        Color::Green => Color::LightGreen,
        Color::Yellow => Color::LightYellow,
        Color::Magenta => Color::LightMagenta,
        Color::Cyan => Color::LightCyan,
        other => other,
    }
}

/// Lift every span's fg to its bright twin, for a row about to be painted with
/// `row_cursor()`. Spans with no explicit fg are left alone — they inherit the
/// cursor row's explicit foreground.
pub fn lift_fg(mut line: Line<'static>) -> Line<'static> {
    for span in &mut line.spans {
        if let Some(fg) = span.style.fg {
            span.style.fg = Some(lift_color(fg));
        }
    }
    line
}

/// Full cursor-row treatment for a widget with no `ListItem` to carry the bar
/// (i.e. `Paragraph`): lift the fgs, pad to `width`, and hang `row_cursor()` off
/// the `Line`. A `Paragraph` only styles cells that hold a grapheme, so the
/// padding is what makes the bar span the row rather than stopping at the text.
/// A `List` needs none of this — `ListItem::style` fills the row itself.
pub fn cursor_row(line: Line<'static>, width: u16) -> Line<'static> {
    let mut line = lift_fg(line);
    let pad = (width as usize).saturating_sub(line.width());
    if pad > 0 {
        line.spans.push(Span::raw(" ".repeat(pad)));
    }
    line.style(row_cursor())
}

/// Keep labels distinct without drawing a rule through the column gaps.
pub fn col_header() -> Style {
    title().fg(Color::Indexed(109))
}

/// A single key-hint fragment: bold accent key + terminal-default label.
pub fn key_hint(key: &str, label: &str) -> Vec<Span<'static>> {
    vec![
        Span::styled(
            key.to_string(),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(" {label}")),
    ]
}

/// Animated spinner frame for the given tick (Running and Cancelling both animate).
pub fn spinner(tick: u8) -> &'static str {
    SPINNER_FRAMES[(tick as usize / 2) % SPINNER_FRAMES.len()]
}

pub fn overlay_border_warn() -> Style {
    Style::default().fg(Color::Yellow)
} // cancel/clear/reset/quit
pub fn overlay_border_danger() -> Style {
    Style::default().fg(Color::Red)
} // destructive confirms
pub fn overlay_border_success() -> Style {
    Style::default().fg(Color::Green)
}
pub fn overlay_border_explorer() -> Style {
    Style::default().fg(Color::LightBlue)
}
pub fn overlay_border_accent() -> Style {
    Style::default().fg(ACCENT)
}

pub fn multi_select_marker() -> Style {
    Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD)
}
pub fn multi_select_item() -> Style {
    Style::default().fg(Color::Yellow)
}
/// Marker for a resource implicitly covered by a selected module prefix.
pub fn covered_marker() -> Style {
    Style::default().fg(MUTED)
}
pub fn plan_marker() -> Style {
    Style::default()
        .fg(Color::Green)
        .add_modifier(Modifier::BOLD)
}
/// Marker for a cached plan that was scoped with `-target=` (partial plan).
pub fn plan_marker_targeted() -> Style {
    Style::default().fg(MARK).add_modifier(Modifier::BOLD)
}
/// Plain `Blue` is the darkest non-black ANSI color and reads poorly on both the
/// cursor bar and dark terminals, so the command column starts out bright.
pub fn command_text() -> Style {
    Style::default().fg(Color::LightBlue)
}
pub fn dim() -> Style {
    muted()
}

pub fn status_style(status: &TaskStatus) -> Style {
    match status {
        TaskStatus::Pending => Style::default().fg(MUTED),
        TaskStatus::Running => Style::default().fg(MARK),
        TaskStatus::Cancelling => Style::default().fg(WARN),
        TaskStatus::Success => Style::default().fg(OK),
        TaskStatus::Failed => Style::default().fg(ERR).add_modifier(Modifier::BOLD),
        TaskStatus::Cancelled => Style::default().fg(MUTED),
    }
}

/// Static status icon, for lists that don't animate.
pub fn status_icon(status: &TaskStatus) -> &'static str {
    match status {
        TaskStatus::Pending => "○",
        TaskStatus::Running => "⟳",
        TaskStatus::Cancelling => "◐",
        TaskStatus::Success => "✓",
        TaskStatus::Failed => "✗",
        TaskStatus::Cancelled => "⊘",
    }
}

const SPINNER_FRAMES: &[&str] = &["◐", "◓", "◑", "◒"];

pub const COUNT_ADD: Color = Color::Green;
pub const COUNT_CHANGE: Color = Color::Yellow;
pub const COUNT_DESTROY: Color = Color::Red;
pub const COUNT_IMPORT: Color = Color::Cyan;
pub const COUNT_FORGET: Color = Color::DarkGray;
pub const COUNT_NONE: Color = Color::DarkGray;

#[cfg(test)]
mod tests {
    use super::*;

    /// ANSI foregrounds used on selectable rows. `lift_color` is the one
    /// funnel cursor-row text passes through, so proving the mapping here covers
    /// every producer that feeds it.
    const PALETTE: &[Color] = &[
        ACCENT,
        MUTED,
        MARK,
        OK,
        ERR,
        WARN,
        COUNT_ADD,
        COUNT_CHANGE,
        COUNT_DESTROY,
        COUNT_IMPORT,
        COUNT_FORGET,
        COUNT_NONE,
        Color::Black,
        Color::Blue,
        Color::Reset,
        Color::White,
        Color::Gray,
        Color::LightBlue,
    ];

    /// No foreground should disappear into the cursor fill.
    #[test]
    fn lift_color_never_yields_the_cursor_background() {
        for &c in PALETTE {
            assert_ne!(
                lift_color(c),
                CURSOR_BG,
                "{c:?} lifts to the cursor bar's own colour — it would be invisible"
            );
        }
    }

    /// `lift_color(fg) == fg` is the invariant the render tests assert against
    /// every cell drawn on the bar, so lifting has to be a fixed point.
    #[test]
    fn lift_color_is_idempotent() {
        for &c in PALETTE {
            assert_eq!(lift_color(lift_color(c)), lift_color(c), "{c:?}");
        }
    }

    #[test]
    fn lift_fg_leaves_unstyled_spans_alone() {
        let line = Line::from(vec![
            Span::raw("plain"),
            Span::styled("muted", muted()),
            Span::styled("cmd", command_text()),
        ]);
        let lifted = lift_fg(line);
        assert_eq!(lifted.spans[0].style.fg, None, "no fg to lift");
        assert_eq!(lifted.spans[1].style.fg, Some(Color::Gray));
        assert_eq!(lifted.spans[2].style.fg, Some(Color::LightBlue));
    }

    /// A `Paragraph` only styles cells holding a grapheme, so the bar reaches the
    /// full row width only if the line is padded out to it.
    #[test]
    fn cursor_row_pads_to_the_full_width() {
        let row = cursor_row(Line::from(Span::raw("abc")), 10);
        assert_eq!(row.width(), 10);
        assert_eq!(row.style.bg, Some(CURSOR_BG));
    }

    /// Padding must never truncate or panic when the content already overflows.
    #[test]
    fn cursor_row_handles_content_wider_than_the_row() {
        let row = cursor_row(Line::from(Span::raw("abcdefghij")), 4);
        assert_eq!(row.width(), 10);
    }
}
