/// How long ago something happened, given its age in seconds: `42s ago`.
pub fn ago(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s ago")
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else {
        format!("{}h ago", secs / 3600)
    }
}

/// One displayable piece of a line of task output, as `pieces` yields it.
pub enum Piece<'a> {
    /// A character to show. The only control character among them is a tab.
    Char(char),
    /// The parameters of an SGR (colour) sequence: `1;32` for `ESC [ 1;32 m`.
    Sgr(&'a str),
}

/// Split a line of output into its text and its colour changes, dropping
/// everything else a terminal would act on: cursor movement, OSC and the other
/// string sequences (which can write the clipboard or set the title), charset
/// switches, and stray C0/C1 controls. The line comes from a provider or a
/// provisioner script, so none of that is trusted with rug's terminal.
///
/// A carriage return drops the text before it once more text follows, which is
/// how progress (`10%\r20%\r100%`) ends up looking on a terminal. Colour set
/// before it stays in force. A shorter text would leave the end of a longer
/// one standing on a real terminal; that leftover is not worth showing.
///
/// Everything that needs a line's text goes through here, which is what keeps
/// char offsets into one reading of it valid in another. Input is one line: a
/// newline is a control like any other. An unterminated sequence runs to the
/// end of the line, and its remainder on the next line is plain text by then.
pub fn pieces(s: &str) -> impl Iterator<Item = Piece<'_>> {
    // Index of the last carriage return that has text after it.
    let mut overwritten = 0;
    if s.contains('\r') {
        let mut returned = None;
        for (i, piece) in raw_pieces(s).enumerate() {
            match piece {
                Piece::Char('\r') => returned = Some(i),
                Piece::Char(_) => overwritten = returned.take().unwrap_or(overwritten),
                Piece::Sgr(_) => {}
            }
        }
    }
    let shown = raw_pieces(s).enumerate().filter(
        move |(i, piece)| !matches!(piece, Piece::Char(c) if *c == '\r' || *i < overwritten),
    );
    shown.map(|(_, piece)| piece)
}

/// `pieces` with the carriage returns, and what they overwrite, still in.
fn raw_pieces(s: &str) -> impl Iterator<Item = Piece<'_>> {
    let mut rest = s;
    std::iter::from_fn(move || loop {
        let ch = rest.chars().next()?;
        let after = &rest[ch.len_utf8()..];
        // C1 controls are the one-character spelling of the same introducers.
        let (introducer, body) = match ch {
            '\x1b' => match after.chars().next() {
                Some(c @ ('[' | ']' | 'P' | 'X' | '^' | '_')) => (c, &after[1..]),
                _ => {
                    rest = skip_escape(after);
                    continue;
                }
            },
            '\u{9b}' => ('[', after),
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => (']', after),
            _ => {
                rest = after;
                if ch.is_control() && !matches!(ch, '\t' | '\r') {
                    continue;
                }
                return Some(Piece::Char(ch));
            }
        };
        if introducer != '[' {
            rest = skip_string(body);
            continue;
        }
        let (sgr, tail) = split_csi(body);
        rest = tail;
        if let Some(params) = sgr {
            return Some(Piece::Sgr(params));
        }
    })
}

/// What follows a CSI sequence whose introducer has been read, plus its
/// parameters if it is an SGR. A private marker (`ESC [ > 4 m`) makes it
/// something else. A character that cannot be part of the sequence ends it.
fn split_csi(body: &str) -> (Option<&str>, &str) {
    let Some(end) = body.find(|c| !('\x20'..='\x3f').contains(&c)) else {
        return (None, "");
    };
    let (params, tail) = body.split_at(end);
    if !tail.starts_with(|c| ('\x40'..='\x7e').contains(&c)) {
        return (None, tail);
    }
    let is_sgr = tail.starts_with('m')
        && params
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, ';' | ':'));
    (is_sgr.then_some(params), &tail[1..])
}

/// What follows an OSC, DCS, APC, PM or SOS string: past its terminator (BEL,
/// ST, or a CAN/SUB abort), or from the next escape, which cuts it short.
fn skip_string(body: &str) -> &str {
    let ends = ['\x07', '\x18', '\x1a', '\x1b', '\u{9c}'];
    let Some((end, terminator)) = body.char_indices().find(|(_, c)| ends.contains(c)) else {
        return "";
    };
    let tail = &body[end..];
    if terminator == '\x1b' {
        return tail.strip_prefix("\x1b\\").unwrap_or(tail);
    }
    &tail[terminator.len_utf8()..]
}

/// What follows a plain escape such as `ESC ( B`, given the text after ESC.
fn skip_escape(after: &str) -> &str {
    let tail = after.trim_start_matches(|c| ('\x20'..='\x2f').contains(&c));
    tail.strip_prefix(|c| ('\x30'..='\x7e').contains(&c))
        .unwrap_or(tail)
}

/// The text of a line: no escape sequences and no control characters except
/// tabs (see `pieces`).
/// Terraform and tofu emit ANSI colours even when piped on some configurations.
pub fn strip_ansi(s: &str) -> String {
    pieces(s)
        .filter_map(|piece| match piece {
            Piece::Char(c) => Some(c),
            Piece::Sgr(_) => None,
        })
        .collect()
}

/// `strip_ansi` that leaves the colours in: safe to print to a terminal.
pub fn keep_sgr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for piece in pieces(s) {
        match piece {
            Piece::Char(c) => out.push(c),
            Piece::Sgr(params) => {
                out.push_str("\x1b[");
                out.push_str(params);
                out.push('m');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Progress shows its last state, in the colour a terminal would use, and a
    /// return with nothing to show after it erases nothing.
    #[test]
    fn carriage_return_overwrites() {
        for (input, text, coloured) in [
            ("10%\r20%\r100%", "100%", "100%"),
            ("\x1b[32m10%\r20%\x1b[0m", "20%", "\x1b[32m20%\x1b[0m"),
            ("\r\x1b[Kdone", "done", "done"),
            ("done\r", "done", "done"),
            ("50%\rdone\r\r\x1b[0m\x1b[K", "done", "done\x1b[0m"),
            // Inside a title sequence it is not a carriage return.
            ("a\x1b]0;x\ry\x07b", "ab", "ab"),
            ("\r", "", ""),
        ] {
            assert_eq!(strip_ansi(input), text, "{input:?}");
            assert_eq!(keep_sgr(input), coloured, "{input:?}");
        }
    }

    #[test]
    fn plain_text_passthrough() {
        assert_eq!(strip_ansi("hello world"), "hello world");
    }

    #[test]
    fn strips_ansi_sequences() {
        assert_eq!(strip_ansi("\x1b[1m\x1b[32mhello\x1b[0m"), "hello");
    }

    #[test]
    fn handles_unterminated_escape() {
        assert_eq!(strip_ansi("abc\x1b["), "abc");
    }

    /// Everything a terminal would act on goes; the text around it stays.
    #[test]
    fn drops_every_kind_of_sequence() {
        for (input, text) in [
            // String sequences, by each terminator.
            ("a\x1b]52;c;UFdO\x07b", "ab"),
            ("a\x1b]0;title\x1b\\b", "ab"),
            ("a\x1b]0;title\u{9c}b", "ab"),
            ("a\x1bPq#0\x1b\\b", "ab"),
            ("a\x1b_apc\x1b\\b", "ab"),
            ("a\x1b^pm\x1b\\b", "ab"),
            ("a\x1bXsos\x1b\\b", "ab"),
            ("a\x1bPtmux;\x1b\x1b]52;c;UFdO\x07\x1b\\b", "ab"),
            // The same with C1 introducers.
            ("a\u{9d}52;c;UFdO\x07b", "ab"),
            ("a\u{9b}2Jb", "ab"),
            // CSI that isn't colour, including a final byte that is no letter.
            ("a\x1b[2J\x1b[1;1H\x1b[?25l\x1b[3~b", "ab"),
            // Two-character and charset escapes.
            ("a\x1b(B\x1b7\x1b=\x1bcb", "ab"),
            // Stray controls, but not tabs.
            ("a\x08\x07\0\x7f\u{85}b\tc", "ab\tc"),
        ] {
            assert_eq!(strip_ansi(input), text, "{input:?}");
            assert_eq!(keep_sgr(input), text, "{input:?}");
        }
    }

    /// Sequences that never end, or that another one interrupts. A string
    /// split over two lines of output is harmless in both halves.
    #[test]
    fn handles_broken_sequences() {
        for (input, text) in [
            ("a\x1b", "a"),
            ("a\x1b(", "a"),
            ("a\x1b[31", "a"),
            ("a\x1b]52;c;UFdO", "a"),
            ("UFdO\x07b", "UFdOb"),
            ("a\x1b]0;x\x1b[2Kb", "ab"),
            ("a\x1b[3\x1b[2Kb", "ab"),
            ("a\x1b[3é", "aé"),
            ("a\x1b\x1b\x1b[2Kb", "ab"),
            ("a\x1bé", "aé"),
        ] {
            assert_eq!(strip_ansi(input), text, "{input:?}");
            assert_eq!(keep_sgr(input), text, "{input:?}");
        }
    }

    /// Only true SGR survives: `ESC [ > … m` sets a keyboard mode instead.
    #[test]
    fn keep_sgr_keeps_colour_only() {
        assert_eq!(
            keep_sgr("\x1b[1;32mok\x1b[0m\x1b]0;t\x07\x1b[>4;2m\x1b[4:3mx\x1b[m\t."),
            "\x1b[1;32mok\x1b[0m\x1b[4:3mx\x1b[m\t."
        );
    }

    /// Whatever the pieces are spliced into, no control character but a tab
    /// gets through, and `keep_sgr` differs from `strip_ansi` only by SGR.
    #[test]
    fn no_control_survives_any_splice() {
        let parts = [
            "\x1b", "[", "]", "P", "3", "m", ";", "\x07", "\\", "\u{9b}", "\u{9d}", "\u{9c}", "é",
            "\r", "(", "\x18",
        ];
        let n = parts.len();
        for i in 0..n.pow(4) {
            let s: String = (0..4).map(|k| parts[i / n.pow(k) % n]).collect();
            let text = strip_ansi(&s);
            assert!(!text.contains(char::is_control), "{s:?} -> {text:?}");
            assert_eq!(strip_ansi(&keep_sgr(&s)), text, "{s:?}");
        }
    }
}
