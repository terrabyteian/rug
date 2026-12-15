//! Single-line key-hint bar rendered at the bottom of the Select and Run
//! screens. Hints are `(key, label)` pairs joined by two spaces; when the row
//! is too narrow drop trailing hints but keep help visible.

use ratatui::{
    layout::Rect,
    text::{Line, Span},
    Frame,
};

use crate::ui::theme;

/// Render a keybar of `(key, label)` hints into a single-row `area`,
/// reserving the right edge for help.
pub fn render_keybar(f: &mut Frame, area: Rect, hints: &[(&str, &str)]) {
    if area.height == 0 {
        return;
    }
    f.buffer_mut().set_style(area, theme::bar());
    let help = Line::from(vec![Span::styled("?", theme::badge()), Span::raw(" help")]);
    let max = (area.width as usize).saturating_sub(help.width() + 2);
    let mut spans = Vec::new();
    let mut width = 0;
    for (key, label) in hints {
        let hint = [
            Span::styled(*key, theme::bar_key()),
            Span::raw(format!(" {label}")),
        ];
        let sep = if spans.is_empty() { 0 } else { 2 };
        width += sep + hint.iter().map(Span::width).sum::<usize>();
        if width > max {
            break;
        }
        if sep > 0 {
            spans.push(Span::raw("  "));
        }
        spans.extend(hint);
    }
    f.render_widget(help.right_aligned(), area);
    f.render_widget(ratatui::widgets::Paragraph::new(Line::from(spans)), area);
}
