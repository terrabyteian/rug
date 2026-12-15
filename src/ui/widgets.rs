//! Small shared render helpers used by more than one screen.

use ratatui::{
    style::{Color, Style},
    text::Span,
    widgets::{Block, BorderType},
};

use crate::task::ResourceCounts;
use crate::ui::theme;

/// Build coloured spans for resource operation counts.
///
/// Returns empty vec if there is nothing meaningful to show yet.
/// Shows `=` (dimmed) when a summary line confirmed no resource changes.
/// Shows coloured non-zero counts only:
///   +N  green   — add
///   ~N  yellow  — change
///   -N  red     — destroy
///   iN  cyan    — import
///   fN  gray    — forget (remove from state, OpenTofu)
pub fn count_spans(counts: &ResourceCounts) -> Vec<Span<'static>> {
    // No summary line seen yet — nothing to display.
    if !counts.has_summary && !counts.no_changes {
        return vec![];
    }

    // "No changes." or a real summary with everything at zero.
    if counts.no_changes || counts.all_zero() {
        return vec![Span::styled(
            "  =".to_string(),
            Style::default().fg(theme::COUNT_NONE),
        )];
    }

    let mut spans = Vec::new();

    let entries: &[(u32, &str, &str, Color)] = &[
        (counts.add, "+", "add", theme::COUNT_ADD),
        (counts.change, "~", "change", theme::COUNT_CHANGE),
        (counts.destroy, "-", "destroy", theme::COUNT_DESTROY),
        (counts.import, "i", "import", theme::COUNT_IMPORT),
        (counts.forget, "f", "forget", theme::COUNT_FORGET),
    ];

    for &(n, sym, label, color) in entries {
        if n > 0 {
            spans.push(Span::styled(
                format!("  {sym}{n} {label}"),
                Style::default().fg(color),
            ));
        }
    }

    spans
}

/// Keep the leaf visible when a deep path exceeds its column.
pub fn path_tail(path: &str, width: usize) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
    if path.width() <= width {
        return path.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut remaining = width - 1;
    let mut start = path.len();
    for (i, ch) in path.char_indices().rev() {
        let Some(rest) = remaining.checked_sub(ch.width().unwrap_or(0)) else {
            break;
        };
        remaining = rest;
        start = i;
    }
    format!("…{}", &path[start..])
}

/// Both lists reserve three cells for focus and selection, even at 40 columns.
pub fn module_spans(name: &str, width: usize, cursor: bool, marked: bool) -> Vec<Span<'static>> {
    let mut spans = vec![
        if cursor {
            Span::styled(theme::CURSOR_BAR, theme::app_title())
        } else {
            Span::raw(" ")
        },
        if marked {
            Span::styled("● ", theme::multi_select_marker())
        } else {
            Span::raw("  ")
        },
    ];
    let name = path_tail(name, width);
    let split = name.rfind('/').map_or(0, |i| i + 1);
    let (parent, leaf) = name.split_at(split);
    spans.push(Span::styled(parent.to_owned(), theme::muted()));
    spans.push(Span::styled(
        leaf.to_owned(),
        if marked {
            theme::multi_select_marker()
        } else {
            theme::title()
        },
    ));
    spans
}

pub fn screen_title(screen: &'static str) -> Vec<Span<'static>> {
    vec![
        Span::styled(" rug ", theme::badge()),
        Span::styled(format!(" {screen}  "), theme::title()),
    ]
}

pub fn panel(border: Style) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(border)
        .title_style(border.patch(theme::title()))
}
