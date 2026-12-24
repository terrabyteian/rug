//! Key hints that fit: `fit` leaves whole hints out of a row that is too narrow,
//! the least important first, so none is ever cut in the middle. `render_keybar`
//! is the single-row bar at the bottom of the Select and Run screens.

use ratatui::{
    layout::Rect,
    text::{Line, Span},
    Frame,
};
use unicode_width::UnicodeWidthStr;

use crate::ui::theme;

/// A key, what it does, and its rank: 0 is the last to go when space is short.
pub type Hint = (u8, &'static str, &'static str);

/// The items that fit into `width` with `gap` columns between them, in the order
/// given. The highest rank is left out first.
pub fn fit<T: Copy>(
    items: &[(u8, T)],
    gap: usize,
    width: usize,
    measure: impl Fn(T) -> usize,
) -> Vec<T> {
    let mut kept = items.to_vec();
    while kept.iter().map(|&(_, t)| measure(t) + gap).sum::<usize>() > width + gap {
        let Some(last) = (0..kept.len()).max_by_key(|&i| kept[i].0) else {
            break;
        };
        kept.remove(last);
    }
    kept.into_iter().map(|(_, t)| t).collect()
}

/// The first of `options` that fits beside what already takes `used` of
/// `width`, or nothing.
pub fn first_fit(options: &[&'static str], used: usize, width: usize) -> &'static str {
    let fits = |o: &&&str| used + o.width() <= width;
    options.iter().find(fits).copied().unwrap_or("")
}

/// What the keys of an open filter or search field do, shown after its text.
pub const FIELD_HINTS: &[&str] = &["  enter keep · esc clear", "  esc clear"];
/// Room for the shortest of them, which the text has to leave.
pub const FIELD_HINT_MIN: u16 = 11;

/// Render a keybar into a single-row `area`, reserving the right edge for help.
pub fn render_keybar(f: &mut Frame, area: Rect, hints: &[Hint]) {
    if area.height == 0 {
        return;
    }
    f.buffer_mut().set_style(area, theme::bar());
    let help = Line::from(vec![Span::styled("?", theme::badge()), Span::raw(" help")]);
    let max = (area.width as usize).saturating_sub(help.width() + 2);
    let hints: Vec<_> = hints.iter().map(|&(rank, k, l)| (rank, (k, l))).collect();
    let mut spans = Vec::new();
    for (key, label) in fit(&hints, 2, max, |(k, l)| k.width() + 1 + l.width()) {
        if !spans.is_empty() {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(key, theme::bar_key()));
        spans.push(Span::raw(format!(" {label}")));
    }
    f.render_widget(help.right_aligned(), area);
    f.render_widget(ratatui::widgets::Paragraph::new(Line::from(spans)), area);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_least_important_hints_go_first_and_whole() {
        let hints = [(3, "[a] One"), (1, "[b] Two"), (0, "[c] Three")];
        let at = |width| fit(&hints, 2, width, str::len);
        assert_eq!(at(27), ["[a] One", "[b] Two", "[c] Three"]);
        assert_eq!(at(26), ["[b] Two", "[c] Three"]);
        assert_eq!(at(17), ["[c] Three"]);
        assert!(at(8).is_empty());
    }
}
