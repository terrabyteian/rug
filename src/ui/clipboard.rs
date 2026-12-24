//! Clipboard integration: native clipboard via arboard, plus OSC 52 for tmux/SSH.

use std::io;
#[cfg(not(test))]
use std::io::Write;
#[cfg(not(test))]
use std::sync::{Mutex, PoisonError};

/// Cap on raw text bytes before base64 (terminals limit OSC 52 payloads).
#[cfg(not(test))]
const MAX_OSC52_BYTES: usize = 1_000_000;

/// RFC 4648 standard-alphabet base64 with padding (hand-rolled: not worth a dep).
fn b64(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let mut result = String::new();
    let mut i = 0;

    // Process 3-byte chunks.
    while i + 3 <= data.len() {
        let b1 = data[i];
        let b2 = data[i + 1];
        let b3 = data[i + 2];

        result.push(TABLE[(b1 >> 2) as usize] as char);
        result.push(TABLE[(((b1 & 0x03) << 4) | (b2 >> 4)) as usize] as char);
        result.push(TABLE[(((b2 & 0x0f) << 2) | (b3 >> 6)) as usize] as char);
        result.push(TABLE[(b3 & 0x3f) as usize] as char);

        i += 3;
    }

    // Process remaining bytes.
    let remaining = data.len() - i;
    if remaining == 1 {
        let b1 = data[i];
        result.push(TABLE[(b1 >> 2) as usize] as char);
        result.push(TABLE[((b1 & 0x03) << 4) as usize] as char);
        result.push_str("==");
    } else if remaining == 2 {
        let b1 = data[i];
        let b2 = data[i + 1];
        result.push(TABLE[(b1 >> 2) as usize] as char);
        result.push(TABLE[(((b1 & 0x03) << 4) | (b2 >> 4)) as usize] as char);
        result.push(TABLE[((b2 & 0x0f) << 2) as usize] as char);
        result.push('=');
    }

    result
}

/// Truncate `s` to at most `max` bytes without splitting a UTF-8 char.
/// Returns a slice at a char boundary.
fn truncate_on_char_boundary(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    // Walk backwards from `max` to find a valid UTF-8 boundary.
    for i in (0..=max).rev() {
        if s.is_char_boundary(i) {
            return &s[..i];
        }
    }
    // Should not happen if max > 0, but fallback to empty string.
    ""
}

/// The OSC 52 set-clipboard sequence for `text`. In tmux it is sent twice, as
/// each form needs another option there: as it is, which tmux takes with
/// `set-clipboard on`, and wrapped in a DCS passthrough (every ESC doubled) for
/// the terminal around it, which tmux 3.3 and later drop unless
/// `allow-passthrough` is on. The one that is not enabled is ignored.
pub fn osc52_sequence(text: &str, in_tmux: bool) -> String {
    let encoded = b64(text.as_bytes());
    let plain = format!("\x1b]52;c;{}\x07", encoded);

    if !in_tmux {
        return plain;
    }

    // Wrap for tmux: replace every ESC (\x1b) with ESC ESC (\x1b\x1b).
    let escaped = plain.replace('\x1b', "\x1b\x1b");
    format!("{plain}\x1bPtmux;{escaped}\x1b\\")
}

/// The native clipboard, open from the first copy until `release`. On X11 the
/// program that copied hands out the text each time another one pastes, so
/// closing it after the copy loses the text.
#[cfg(not(test))]
static NATIVE: Mutex<Option<arboard::Clipboard>> = Mutex::new(None);

/// Write to the clipboard in `held`, opening one if there is none, and leave it
/// there. One that failed is dropped, so the next copy opens another.
fn write_and_keep<C, E>(
    held: &mut Option<C>,
    open: impl FnOnce() -> Result<C, E>,
    write: impl FnOnce(&mut C) -> Result<(), E>,
) -> Result<(), E> {
    let mut clipboard = match held.take() {
        Some(clipboard) => clipboard,
        None => open()?,
    };
    write(&mut clipboard)?;
    *held = Some(clipboard);
    Ok(())
}

/// Let go of the native clipboard as rug exits. On X11 this offers the text to
/// a clipboard manager, if one runs; without one it goes with rug.
pub fn release() {
    #[cfg(not(test))]
    drop(NATIVE.lock().unwrap_or_else(PoisonError::into_inner).take());
}

/// Best-effort copy: arboard native clipboard (errors ignored — headless/SSH
/// setups lack one), then OSC 52 to stdout. Arboard receives the full text;
/// the OSC 52 payload is truncated to MAX_OSC52_BYTES at a char boundary.
pub fn copy_to_clipboard(text: &str) -> io::Result<()> {
    // Under `cargo test`, UI tests drive the real mouse-release path; without
    // this guard they would clobber the developer's clipboard and leak OSC 52
    // escapes into test output.
    #[cfg(test)]
    {
        let _ = text;
        Ok(())
    }
    #[cfg(not(test))]
    {
        // Try native clipboard with the full text; ignore errors.
        let _ = write_and_keep(
            &mut NATIVE.lock().unwrap_or_else(PoisonError::into_inner),
            arboard::Clipboard::new,
            |clipboard| clipboard.set_text(text),
        );

        // Truncate to MAX_OSC52_BYTES at a char boundary for the OSC 52 payload only.
        let truncated = truncate_on_char_boundary(text, MAX_OSC52_BYTES);

        // Detect tmux.
        let in_tmux = std::env::var_os("TMUX").is_some();

        // Write OSC 52 sequence.
        let sequence = osc52_sequence(truncated, in_tmux);
        let mut stdout = io::stdout();
        stdout.write_all(sequence.as_bytes())?;
        stdout.flush()?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// X11 takes the text away with the clipboard that wrote it, so a copy
    /// leaves that one open for the next. One that fails is replaced.
    #[test]
    fn the_clipboard_stays_open_after_a_copy() {
        let mut held: Option<Vec<&str>> = None;
        let new = || Ok::<_, ()>(Vec::new());
        let copy = |text| {
            move |clipboard: &mut Vec<&'static str>| {
                clipboard.push(text);
                Ok(())
            }
        };

        assert!(write_and_keep(&mut held, new, copy("a")).is_ok());
        assert_eq!(held.as_deref(), Some(&["a"][..]));
        assert!(write_and_keep(&mut held, new, copy("b")).is_ok());
        assert_eq!(held.as_deref(), Some(&["a", "b"][..]));

        assert!(write_and_keep(&mut held, new, |_| Err(())).is_err());
        assert_eq!(held, None);
        assert!(write_and_keep(&mut held, new, copy("c")).is_ok());
        assert_eq!(held.as_deref(), Some(&["c"][..]));
    }

    #[test]
    fn test_b64_empty() {
        assert_eq!(b64(b""), "");
    }

    #[test]
    fn test_b64_single() {
        assert_eq!(b64(b"f"), "Zg==");
    }

    #[test]
    fn test_b64_two() {
        assert_eq!(b64(b"fo"), "Zm8=");
    }

    #[test]
    fn test_b64_three() {
        assert_eq!(b64(b"foo"), "Zm9v");
    }

    #[test]
    fn test_b64_four() {
        assert_eq!(b64(b"foob"), "Zm9vYg==");
    }

    #[test]
    fn test_b64_five() {
        assert_eq!(b64(b"fooba"), "Zm9vYmE=");
    }

    #[test]
    fn test_b64_six() {
        assert_eq!(b64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn test_b64_null_and_ff() {
        assert_eq!(b64(&[0x00]), "AA==");
        assert_eq!(b64(&[0xff]), "/w==");
        assert_eq!(b64(&[0x00, 0xff]), "AP8=");
    }

    #[test]
    fn test_osc52_sequence_plain() {
        let result = osc52_sequence("test", false);
        assert_eq!(result, "\x1b]52;c;dGVzdA==\x07");
    }

    /// tmux gets the plain form, for `set-clipboard on`, and then the wrapped
    /// one, for `allow-passthrough on`: with only one of them, a copy went
    /// nowhere under the other setting.
    #[test]
    fn test_osc52_sequence_tmux() {
        let result = osc52_sequence("test", true);
        let plain = "\x1b]52;c;dGVzdA==\x07";
        // ESC doubled, inside \x1bPtmux;...\x1b\\
        let wrapped = "\x1bPtmux;\x1b\x1b]52;c;dGVzdA==\x07\x1b\\";
        assert_eq!(result, format!("{plain}{wrapped}"));
    }

    #[test]
    fn test_truncate_on_char_boundary_within_bounds() {
        let s = "hello";
        assert_eq!(truncate_on_char_boundary(s, 10), "hello");
    }

    #[test]
    fn test_truncate_on_char_boundary_exact() {
        let s = "hello";
        assert_eq!(truncate_on_char_boundary(s, 5), "hello");
    }

    #[test]
    fn test_truncate_on_char_boundary_mid_char() {
        // "café" has 'é' as a multi-byte UTF-8 char (U+00E9 = 0xC3 0xA9).
        let s = "café";
        // Try to cut at byte 4 (would be in the middle of 'é').
        // Should return "caf" (3 bytes).
        assert_eq!(truncate_on_char_boundary(s, 4), "caf");
    }

    #[test]
    fn test_truncate_on_char_boundary_before_multibyte() {
        // "café" is "c" + "a" + "f" + "é" (2 bytes)
        // Truncating at byte 3 should give "caf".
        let s = "café";
        assert_eq!(truncate_on_char_boundary(s, 3), "caf");
    }

    #[test]
    fn test_truncate_on_char_boundary_include_multibyte() {
        // "café" is "c" (1) + "a" (1) + "f" (1) + "é" (2) = 5 bytes.
        // Truncating at byte 5 should include "café".
        let s = "café";
        assert_eq!(truncate_on_char_boundary(s, 5), "café");
    }

    #[test]
    fn test_truncate_on_char_boundary_zero_max() {
        let s = "hello";
        assert_eq!(truncate_on_char_boundary(s, 0), "");
    }

    #[test]
    fn test_osc52_with_special_chars() {
        // OSC 52 with text containing newlines and special chars.
        let text = "line1\nline2";
        let result = osc52_sequence(text, false);
        // Base64 of "line1\nline2" is "bGluZTEKbGluZTI="
        assert_eq!(result, "\x1b]52;c;bGluZTEKbGluZTI=\x07");
    }
}
