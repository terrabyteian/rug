//! Search in the output pane (`/` on the Run screen), and holding the pane
//! still while output arrives: on a match, where the user scrolled to, or under
//! a text selection.
//!
//! Matches are char ranges into the ANSI-stripped line, the same coordinates
//! `ui::output_layout` lays rows out in and `SelPos` uses, so they stay valid
//! across resizes, wrap toggles and appended output.

use std::ops::Range;

use crate::app::{App, SelPos};
use crate::ui::output_layout;
use crate::util::strip_ansi;

/// One occurrence of the query. Ranges are never empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    pub line: usize,
    pub chars: Range<usize>,
}

/// Keeps the output pane on one piece of content while output streams in.
/// `RunSession::output_scroll` counts from the tail, so on its own it moves
/// with every new line, and at 0 it follows them.
#[derive(Debug, Clone, Copy)]
pub struct OutputPin {
    /// Display task `pos` refers to; the pin goes when that changes.
    pub task: Option<usize>,
    pub pos: SelPos,
    /// Pane row `pos` is held at. `None` until the next draw brings it into
    /// view, which knows the pane's real size.
    pub row: Option<usize>,
    /// Only there so that text being selected stays under the mouse: the pane
    /// follows the output again once the selection is gone.
    pub selecting: bool,
}

/// The query, and where it occurs in the display task's output. It belongs to
/// the session, not to a row: moving the board cursor searches that module.
#[derive(Default)]
pub struct OutputSearch {
    pub query: String,
    /// Whether the search field is taking keystrokes.
    pub typing: bool,
    /// The view from before the search. Typing looks from here on, and `Esc`
    /// out of the field comes back to it.
    from_scroll: usize,
    from_pin: Option<OutputPin>,
    from_line: usize,
    /// What `matches` covers: the first `lines_seen` lines of `task`.
    task: Option<usize>,
    lines_seen: usize,
    /// In document order.
    matches: Vec<Match>,
    /// Index into `matches`. `None` until a jump picks one.
    current: Option<usize>,
}

impl OutputSearch {
    /// Bring the matches up to date. Cheap to call every frame: only appended
    /// lines are searched, unless the query or the task changed.
    pub fn sync(&mut self, task: Option<usize>, lines: &[String]) {
        if self.task != task || lines.len() < self.lines_seen {
            self.task = task;
            self.restart();
        }
        if self.query.is_empty() {
            return;
        }
        let needle = fold(&self.query);
        for (line, raw) in lines.iter().enumerate().skip(self.lines_seen) {
            let found = find(&strip_ansi(raw), &needle);
            self.matches
                .extend(found.into_iter().map(|chars| Match { line, chars }));
        }
        self.lines_seen = lines.len();
    }

    fn restart(&mut self) {
        self.lines_seen = 0;
        self.matches.clear();
        self.current = None;
    }

    pub fn current(&self) -> Option<&Match> {
        self.matches.get(self.current?)
    }

    /// `(position of the current match from 1, number of matches)`.
    pub fn count(&self) -> (Option<usize>, usize) {
        (self.current.map(|i| i + 1), self.matches.len())
    }

    /// The matches in `line`, each with whether it is the current one.
    pub fn in_line(&self, line: usize) -> impl Iterator<Item = (Range<usize>, bool)> + '_ {
        let start = self.matches.partition_point(|m| m.line < line);
        self.matches[start..]
            .iter()
            .enumerate()
            .take_while(move |(_, m)| m.line == line)
            .map(move |(i, m)| (m.chars.clone(), self.current == Some(start + i)))
    }
}

/// Lowercase one char at a time, so that `find` can tell which char each
/// folded byte came from.
fn fold(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

/// Char ranges of `needle` (already folded) in `text`, ignoring case.
/// Lowercasing can change a char's length, even into several chars (`İ`), so
/// positions in the folded text are mapped back instead of used as they are.
fn find(text: &str, needle: &str) -> Vec<Range<usize>> {
    let folded = fold(text);
    let mut found = folded.match_indices(needle).peekable();
    if needle.is_empty() || found.peek().is_none() {
        return Vec::new();
    }
    // ends[i] = folded bytes up to and including char i.
    let ends: Vec<usize> = text
        .chars()
        .scan(0, |end, c| {
            *end += c.to_lowercase().map(char::len_utf8).sum::<usize>();
            Some(*end)
        })
        .collect();
    found
        .map(|(at, _)| {
            let start = ends.partition_point(|&end| end <= at);
            let last = ends.partition_point(|&end| end < at + needle.len());
            start..last + 1
        })
        .collect()
}

impl App {
    /// Whether the search field is taking keystrokes.
    pub fn run_search_typing(&self) -> bool {
        let search = self.session.as_ref().and_then(|s| s.search.as_ref());
        search.is_some_and(|q| q.typing)
    }

    /// Open an empty search field, dropping the previous query.
    pub fn run_search_open(&mut self) {
        self.resync_output();
        // The field takes the mouse too, so a drag would never see its release.
        self.run_selection_end();
        let (from_line, _) = self.output_view_lines();
        if let Some(s) = self.session.as_mut() {
            s.pending_sel = None;
            s.search = Some(OutputSearch {
                typing: true,
                from_scroll: s.output_scroll,
                from_pin: s.output_pin,
                from_line,
                ..Default::default()
            });
        }
    }

    /// Change the query and show its first match at or after the place the
    /// search began, or the first of all if there is none.
    pub fn run_search_edit(&mut self, edit: impl FnOnce(&mut String)) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        let Some(search) = s.search.as_mut() else {
            return;
        };
        edit(&mut search.query);
        search.restart();
        s.output_scroll = search.from_scroll;
        s.output_pin = search.from_pin;
        self.resync_output();
        self.run_search_jump(|q| {
            let first = q.matches.partition_point(|m| m.line < q.from_line);
            first % q.matches.len()
        });
    }

    /// `Enter` in the field: keep the query, or drop the search if it is empty.
    pub fn run_search_keep(&mut self) {
        if let Some(s) = self.session.as_mut() {
            s.search = s.search.take().filter(|q| !q.query.is_empty());
            if let Some(search) = s.search.as_mut() {
                search.typing = false;
            }
        }
    }

    /// Drop the search; returns whether there was one. Out of the field the
    /// pane goes back to what it showed before, a kept search leaves it where
    /// the user is reading.
    pub fn run_search_clear(&mut self) -> bool {
        let Some(s) = self.session.as_mut() else {
            return false;
        };
        let Some(search) = s.search.take() else {
            return false;
        };
        if search.typing {
            s.output_scroll = search.from_scroll;
            s.output_pin = search.from_pin;
        }
        true
    }

    /// Go to the next match, or the previous one if `back`, around the ends.
    /// With no current match yet (another row, a new task) it starts from what
    /// the pane shows.
    pub fn run_search_step(&mut self, back: bool) {
        self.resync_output();
        let (top, bottom) = self.output_view_lines();
        self.run_search_jump(|q| {
            let n = q.matches.len();
            match (q.current, back) {
                (Some(i), false) => (i + 1) % n,
                (Some(i), true) => (i + n - 1) % n,
                (None, false) => q.matches.partition_point(|m| m.line < top) % n,
                (None, true) => (q.matches.partition_point(|m| m.line <= bottom) + n - 1) % n,
            }
        });
    }

    /// Make the match `pick` chooses the current one and pin the pane to it.
    /// Does nothing without matches, so `pick` can count on having some.
    fn run_search_jump(&mut self, pick: impl FnOnce(&OutputSearch) -> usize) {
        let Some(s) = self.session.as_mut() else {
            return;
        };
        let Some(search) = s.search.as_mut().filter(|q| !q.matches.is_empty()) else {
            return;
        };
        search.current = Some(pick(search));
        if let Some(m) = search.current() {
            s.output_pin = Some(OutputPin {
                task: search.task,
                pos: SelPos {
                    line: m.line,
                    ch: m.chars.start,
                },
                row: None,
                selecting: false,
            });
        }
    }

    /// First and last source line the pane showed at the last draw.
    fn output_view_lines(&self) -> (usize, usize) {
        let height = self.viewport.output.max(1) as usize;
        let total = self.output_layout.total_rows();
        let scroll = self.session.as_ref().map_or(0, |s| s.output_scroll);
        let first = total.saturating_sub(height).saturating_sub(scroll);
        let last = (first + height).min(total).saturating_sub(1);
        let line = |row| self.output_layout.locate(row).map_or(0, |(line, _)| line);
        (line(first), line(last))
    }

    /// Pin the pane to what a manual scroll or the start of a selection has it
    /// show, or let it follow the output if it is at the end: scrolled `down`
    /// there, or never away from it.
    pub fn pin_output(&mut self, down: bool) {
        let Some(s) = self.session.as_ref() else {
            return;
        };
        let was_following = s.output_pin.is_none_or(|pin| pin.selecting);
        let following = s.output_scroll == 0 && (down || was_following);
        let selecting = s.selection.is_some() || s.pending_sel.is_some();
        let pin = (!following || selecting).then(|| {
            let height = self.viewport.output as usize;
            let total = self.output_layout.total_rows();
            let first = total.saturating_sub(height + s.output_scroll);
            let (line, row_in_line) = self.output_layout.locate(first).unwrap_or_default();
            let rows = self.run_output_lines().get(line).map(|raw| {
                let text = strip_ansi(raw);
                self.output_layout.row_ranges(line, &text)
            });
            let row = rows.and_then(|rows| rows.get(row_in_line).cloned());
            OutputPin {
                task: self.run_display_task_id(),
                pos: SelPos {
                    line,
                    ch: row.map_or(0, |row| row.start),
                },
                row: Some(0),
                selecting: following,
            }
        });
        if let Some(s) = self.session.as_mut() {
            s.output_pin = pin;
        }
    }

    /// Lay the output out for a pane of `width`×`height` and settle what it
    /// shows: the pinned content, or `output_scroll` rows up from the tail,
    /// clamped in case the pane or the output changed. Returns the first
    /// display row to draw.
    pub fn place_output(&mut self, width: u16, height: u16) -> usize {
        let wrap = self.session.as_ref().is_some_and(|s| s.output_wrap);
        self.sync_output_layout(width, wrap);
        let Some(s) = self.session.as_ref() else {
            return 0;
        };
        let height = height as usize;
        let max_first = self.output_layout.total_rows().saturating_sub(height);
        let mut first = max_first.saturating_sub(s.output_scroll);

        let lines = self.run_output_lines();
        let text = |line: usize| {
            lines
                .get(line)
                .map(|raw| strip_ansi(raw))
                .unwrap_or_default()
        };
        let mut pin = s.output_pin;
        if let Some(pin) = &mut pin {
            let at = self.output_layout.row_of(pin.pos, &text(pin.pos.line));
            let row = match pin.row {
                Some(row) => row.min(height.saturating_sub(1)),
                // Don't move a pane that already shows it; otherwise leave
                // some lines above for context.
                None if (first..first + height).contains(&at) => at - first,
                None => height / 3,
            };
            first = at.saturating_sub(row).min(max_first);
            pin.row = Some(at.saturating_sub(first));
        }

        // An unwrapped line can run past the right edge, and the match with it.
        let current = s.search.as_ref().and_then(|q| q.current());
        let shifted = current.filter(|_| !wrap).map(|m| {
            let cells = output_layout::shift_to_show(&text(m.line), m.chars.clone(), width);
            (m.line, cells)
        });

        self.output_layout.shifted = shifted;
        if let Some(s) = self.session.as_mut() {
            s.output_scroll = max_first - first;
            s.output_pin = pin;
        }
        first
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str, query: &str) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        find(text, &fold(query))
            .into_iter()
            .map(|r| chars[r].iter().collect())
            .collect()
    }

    #[test]
    fn find_ignores_case_and_does_not_overlap() {
        assert_eq!(found("Error: error ERROR", "eRRor").len(), 3);
        assert_eq!(found("aaaa", "aa").len(), 2);
        assert!(found("abc", "").is_empty());
        assert!(found("", "a").is_empty());
        assert_eq!(find("日本語 Error", "error"), vec![4..9]);
    }

    /// `İ` lowercases to two chars and `K` (Kelvin) to a shorter one. Neither
    /// may shift the ranges after it or run them off the end of the line.
    #[test]
    fn find_survives_case_folding_that_changes_length() {
        assert_eq!(find("İİ error", "error"), vec![3..8]);
        assert_eq!(find("\u{212a}\u{212a} error", "error"), vec![3..8]);
        assert_eq!(found("xİ", "İ"), ["İ"]);
        assert_eq!(found("İstanbul", "i"), ["İ"]);
        // The second half of a folded char still covers the whole char.
        assert_eq!(found("aİb", "\u{307}B"), ["İb"]);
        // Matches that meet inside one char.
        assert_eq!(find("İİİ", "\u{307}i"), vec![0..2, 1..3]);
    }

    /// Searching as lines arrive finds what searching them all at once does,
    /// and leaves the current match alone.
    #[test]
    fn sync_extends_and_restarts() {
        let lines: Vec<String> = (0..10)
            .map(|i| format!("\x1b[3{i}mhit\x1b[0m {i} Hit"))
            .collect();
        let mut search = OutputSearch {
            query: "hit".into(),
            ..Default::default()
        };
        search.sync(Some(1), &lines[..4]);
        assert_eq!(search.matches.len(), 8);
        search.current = Some(7);
        search.sync(Some(1), &lines);
        assert_eq!(search.count(), (Some(8), 20));
        assert_eq!(
            search.in_line(3).collect::<Vec<_>>(),
            [(0..3, false), (6..9, true)]
        );

        // Another task's output, and output that shrank, start over.
        search.sync(Some(2), &lines[..4]);
        assert_eq!(search.count(), (None, 8));
        search.sync(Some(2), &lines[..1]);
        assert_eq!(search.count(), (None, 2));
    }
}
