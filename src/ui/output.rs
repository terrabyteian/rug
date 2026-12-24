use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthChar;

use crate::util::{pieces, Piece};

/// Parse a line of task output into a ratatui `Line`, turning its SGR escape
/// sequences into styled `Span`s and dropping every other one. The spans'
/// contents add up to exactly `strip_ansi(s)`.
///
/// Covers the subset of SGR codes that terraform/tofu actually emits:
/// resets, bold/dim, standard colours (30-37), bright colours (90-97),
/// and compound codes like `1;32`.
pub(crate) fn parse_ansi(s: &str) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut style = Style::default();
    let mut text = String::new();

    for piece in pieces(s) {
        match piece {
            Piece::Char(c) => text.push(c),
            Piece::Sgr(params) => {
                // Flush accumulated text with current style before changing it.
                if !text.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut text), style));
                }
                style = apply_sgr(params, style);
            }
        }
    }

    if !text.is_empty() {
        spans.push(Span::styled(text, style));
    }

    Line::from(spans)
}

/// Distance between tab stops.
const TAB: usize = 8;

/// Cells `ch` fills when drawn at column `col` of its row. A tab runs to the
/// next stop: a terminal would move its cursor there, but a ratatui cell can't
/// hold a tab, so `slice_spans` draws the gap as spaces.
pub(crate) fn cell_width(ch: char, col: usize) -> usize {
    match ch {
        '\t' => TAB - col % TAB,
        _ => UnicodeWidthChar::width(ch).unwrap_or(0),
    }
}

/// Apply one SGR escape sequence (the part between `\x1b[` and `m`) to a
/// `Style`, returning the updated style.  Handles compound codes like `1;32`.
fn apply_sgr(seq: &str, base: Style) -> Style {
    seq.split(';').fold(base, |s, part| match part.trim() {
        // Reset
        "" | "0" => Style::default(),
        // Attributes
        "1" => s.add_modifier(Modifier::BOLD),
        "2" => s.add_modifier(Modifier::DIM),
        "3" => s.add_modifier(Modifier::ITALIC),
        "4" => s.add_modifier(Modifier::UNDERLINED),
        "9" => s.add_modifier(Modifier::CROSSED_OUT),
        // Standard foreground colours (30-37)
        "30" => s.fg(Color::Black),
        "31" => s.fg(Color::Red),
        "32" => s.fg(Color::Green),
        "33" => s.fg(Color::Yellow),
        "34" => s.fg(Color::Blue),
        "35" => s.fg(Color::Magenta),
        "36" => s.fg(Color::Cyan),
        "37" => s.fg(Color::White),
        "39" => s.fg(Color::Reset),
        // Standard background colours (40-47)
        "40" => s.bg(Color::Black),
        "41" => s.bg(Color::Red),
        "42" => s.bg(Color::Green),
        "43" => s.bg(Color::Yellow),
        "44" => s.bg(Color::Blue),
        "45" => s.bg(Color::Magenta),
        "46" => s.bg(Color::Cyan),
        "47" => s.bg(Color::White),
        "49" => s.bg(Color::Reset),
        // Bright foreground colours (90-97)
        "90" => s.fg(Color::DarkGray),
        "91" => s.fg(Color::LightRed),
        "92" => s.fg(Color::LightGreen),
        "93" => s.fg(Color::LightYellow),
        "94" => s.fg(Color::LightBlue),
        "95" => s.fg(Color::LightMagenta),
        "96" => s.fg(Color::LightCyan),
        "97" => s.fg(Color::Gray),
        // Bright background colours (100-107)
        "100" => s.bg(Color::DarkGray),
        "101" => s.bg(Color::LightRed),
        "102" => s.bg(Color::LightGreen),
        "103" => s.bg(Color::LightYellow),
        "104" => s.bg(Color::LightBlue),
        "105" => s.bg(Color::LightMagenta),
        "106" => s.bg(Color::LightCyan),
        "107" => s.bg(Color::Gray),
        // Unknown — leave style unchanged.
        _ => s,
    })
}

/// `line` with each of `marks` patched onto the chars it covers. Marks are char
/// ranges over the line's text, in order; where two overlap the first wins.
pub fn highlight(
    line: Line<'static>,
    marks: impl Iterator<Item = (std::ops::Range<usize>, Style)>,
) -> Line<'static> {
    let mut marks = marks.peekable();
    if marks.peek().is_none() {
        return line;
    }
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut offset = 0usize;
    for span in line.spans {
        let mut text = String::new();
        let mut style = span.style;
        for ch in span.content.chars() {
            while marks.next_if(|(range, _)| range.end <= offset).is_some() {}
            let mark = marks.peek().filter(|(range, _)| range.start <= offset);
            let next = mark.map_or(span.style, |(_, mark)| span.style.patch(*mark));
            if next != style && !text.is_empty() {
                out.push(Span::styled(std::mem::take(&mut text), style));
            }
            style = next;
            text.push(ch);
            offset += 1;
        }
        if !text.is_empty() {
            out.push(Span::styled(text, style));
        }
    }
    Line::from(out)
}

/// Sub-line of `line` covering char range `range`, with the intersection of
/// `sel` restyled reversed and tabs expanded for a row starting at column 0.
/// Both ranges are char indices over the concatenation of the line's span
/// contents (= the ANSI-stripped text).
pub(crate) fn slice_spans(
    line: &Line<'static>,
    range: std::ops::Range<usize>,
    sel: Option<std::ops::Range<usize>>,
) -> Line<'static> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut offset = 0usize;
    let mut col = 0usize;

    for span in line.spans.iter() {
        let chars: Vec<char> = span.content.chars().collect();
        let span_start = offset;
        let span_end = span_start + chars.len();
        offset = span_end;

        // Intersect this span's char range with the requested `range`.
        let lo = range.start.max(span_start);
        let hi = range.end.min(span_end);
        if lo >= hi {
            continue;
        }

        // Split the kept portion further at any `sel` boundaries that fall
        // strictly inside it, so each emitted fragment is either wholly
        // inside or wholly outside the selection.
        let mut points = vec![lo, hi];
        if let Some(sel) = &sel {
            if sel.start > lo && sel.start < hi {
                points.push(sel.start);
            }
            if sel.end > lo && sel.end < hi {
                points.push(sel.end);
            }
        }
        points.sort_unstable();
        points.dedup();

        for w in points.windows(2) {
            let (a, b) = (w[0], w[1]);
            if a >= b {
                continue;
            }
            let mut text = String::new();
            for &ch in &chars[(a - span_start)..(b - span_start)] {
                let width = cell_width(ch, col);
                if ch == '\t' {
                    text.extend(std::iter::repeat_n(' ', width));
                } else {
                    text.push(ch);
                }
                col += width;
            }
            let mut style = span.style;
            if let Some(sel) = &sel {
                if a >= sel.start && b <= sel.end {
                    style = style.add_modifier(Modifier::REVERSED);
                }
            }
            out.push(Span::styled(text, style));
        }
    }

    Line::from(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Marks cross colour changes, keep the text, and may overlap.
    #[test]
    fn highlight_marks_exactly_its_ranges() {
        let line = parse_ansi("ab\x1b[32mcd\x1b[0m日ef");
        let mark = Style::default().bg(Color::Yellow);
        let other = Style::default().bg(Color::Red);
        let marked = highlight(line, [(1..3, mark), (2..5, other)].into_iter());
        let spans: Vec<_> = marked
            .spans
            .iter()
            .map(|s| (s.content.as_ref(), s.style.fg, s.style.bg))
            .collect();
        let green = Some(Color::Green);
        assert_eq!(
            spans,
            [
                ("a", None, None),
                ("b", None, mark.bg),
                ("c", green, mark.bg),
                ("d", green, other.bg),
                ("日", None, other.bg),
                ("ef", None, None),
            ]
        );
    }

    #[test]
    fn slice_mid_span() {
        let line = Line::from(vec![Span::styled(
            "hello world".to_string(),
            Style::default().fg(Color::Green),
        )]);
        let sliced = slice_spans(&line, 3..8, None);
        assert_eq!(sliced.spans.len(), 1);
        assert_eq!(sliced.spans[0].content, "lo wo");
        assert_eq!(sliced.spans[0].style, Style::default().fg(Color::Green));
    }

    #[test]
    fn slice_across_span_boundary() {
        let line = Line::from(vec![
            Span::styled("abc".to_string(), Style::default().fg(Color::Red)),
            Span::styled("defgh".to_string(), Style::default().fg(Color::Blue)),
        ]);
        // Straddle the boundary: "bc" from the first span, "def" from the second.
        let sliced = slice_spans(&line, 1..6, None);
        assert_eq!(sliced.spans.len(), 2);
        assert_eq!(sliced.spans[0].content, "bc");
        assert_eq!(sliced.spans[0].style, Style::default().fg(Color::Red));
        assert_eq!(sliced.spans[1].content, "def");
        assert_eq!(sliced.spans[1].style, Style::default().fg(Color::Blue));
    }

    #[test]
    fn slice_full_range_equals_whole_line() {
        let line = Line::from(vec![Span::styled(
            "abcdef".to_string(),
            Style::default().fg(Color::Yellow),
        )]);
        let sliced = slice_spans(&line, 0..6, None);
        assert_eq!(sliced.spans.len(), 1);
        assert_eq!(sliced.spans[0].content, "abcdef");
    }

    #[test]
    fn slice_empty_range_produces_empty_line() {
        let line = Line::from(vec![Span::styled(
            "abcdef".to_string(),
            Style::default().fg(Color::Yellow),
        )]);
        let sliced = slice_spans(&line, 3..3, None);
        assert!(sliced.spans.is_empty());
    }

    #[test]
    fn slice_range_end_beyond_text_clamps() {
        let line = Line::from(vec![Span::styled(
            "abc".to_string(),
            Style::default().fg(Color::Yellow),
        )]);
        let sliced = slice_spans(&line, 1..1000, None);
        assert_eq!(sliced.spans.len(), 1);
        assert_eq!(sliced.spans[0].content, "bc");
    }

    #[test]
    fn slice_selection_overlay_partial() {
        let line = Line::from(vec![Span::styled(
            "hello world".to_string(),
            Style::default().fg(Color::Green),
        )]);
        // Range covers "hello world" (0..11); sel covers "llo w" (2..7).
        let sliced = slice_spans(&line, 0..11, Some(2..7));
        assert_eq!(sliced.spans.len(), 3);
        assert_eq!(sliced.spans[0].content, "he");
        assert!(!sliced.spans[0]
            .style
            .add_modifier
            .contains(Modifier::REVERSED));
        assert_eq!(sliced.spans[0].style.fg, Some(Color::Green));

        assert_eq!(sliced.spans[1].content, "llo w");
        assert!(sliced.spans[1]
            .style
            .add_modifier
            .contains(Modifier::REVERSED));
        assert_eq!(sliced.spans[1].style.fg, Some(Color::Green));

        assert_eq!(sliced.spans[2].content, "orld");
        assert!(!sliced.spans[2]
            .style
            .add_modifier
            .contains(Modifier::REVERSED));
        assert_eq!(sliced.spans[2].style.fg, Some(Color::Green));
    }

    #[test]
    fn slice_selection_outside_range_no_reverse() {
        let line = Line::from(vec![Span::styled(
            "hello world".to_string(),
            Style::default(),
        )]);
        // sel is entirely outside the kept range.
        let sliced = slice_spans(&line, 0..5, Some(6..11));
        assert!(sliced
            .spans
            .iter()
            .all(|s| !s.style.add_modifier.contains(Modifier::REVERSED)));
    }

    #[test]
    fn slice_selection_none_no_reverse() {
        let line = Line::from(vec![Span::styled(
            "hello world".to_string(),
            Style::default(),
        )]);
        let sliced = slice_spans(&line, 0..11, None);
        assert!(sliced
            .spans
            .iter()
            .all(|s| !s.style.add_modifier.contains(Modifier::REVERSED)));
    }

    /// Tabs line up on stops counted from the row's left edge, across spans.
    #[test]
    fn slice_expands_tabs_to_stops() {
        let line = parse_ansi("NAME\t\x1b[32mREADY\x1b[0m\tAGE");
        let drawn = |range| slice_spans(&line, range, None).to_string();
        assert_eq!(drawn(0..14), "NAME    READY   AGE");
        // A row that starts mid-line has its own column 0.
        assert_eq!(drawn(5..14), "READY   AGE");
    }

    #[test]
    fn slice_multibyte() {
        let line = Line::from(vec![Span::styled(
            "日本語".to_string(),
            Style::default().fg(Color::Cyan),
        )]);
        let sliced = slice_spans(&line, 1..3, None);
        assert_eq!(sliced.spans.len(), 1);
        assert_eq!(sliced.spans[0].content, "本語");
    }

    /// Coordinate-space invariant: `slice_spans` walks char offsets over the
    /// concatenation of `parse_ansi`'s span contents, and callers will index
    /// into that same space using `strip_ansi`. The two must agree on what
    /// the "text" is, char-for-char, or a wrapped display row and its
    /// selection highlight will land on the wrong characters.
    #[test]
    fn parse_ansi_and_strip_ansi_agree_on_text() {
        let cases = [
            "plain text",
            "\x1b[1;32mgreen\x1b[0m mixed",
            "pre\x1b[2Kpost",
            "trailing\x1b[3",
            "a\tb\rc",
            "\x1b[32m10%\r20%\x1b[0m\r",
            "\x1b]52;c;UFdO\x07osc\x1b(B\x1b[31mred\u{9b}2K",
            "cut\x1b]0;off\x1b[1mbold",
        ];
        for s in cases {
            let parsed_text: String = parse_ansi(s)
                .spans
                .iter()
                .map(|sp| sp.content.as_ref())
                .collect();
            let stripped = crate::util::strip_ansi(s);
            assert_eq!(
                parsed_text, stripped,
                "parse_ansi/strip_ansi text mismatch for {s:?}"
            );
        }
    }
}
