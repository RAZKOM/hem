//! ANSI escape sequences inside log lines.
//!
//! A program that colours its output writes `ESC [ 31 m ERROR ESC [ 0 m`
//! into the file when its output is redirected. The sequences are not text:
//! they must not glue themselves to the word that follows (the `m` that ends
//! a colour code is a letter) and they must not be drawn.

const ESC: u8 = 0x1b;

/// Longest sequence looked at; real ones are a handful of bytes.
const MAX_LEN: usize = 32;

/// Length of the CSI sequence (`ESC [ parameters final`) that starts at
/// `at`, if there is one.
pub fn csi_len(buf: &[u8], at: usize) -> Option<usize> {
    if buf.get(at) != Some(&ESC) || buf.get(at + 1) != Some(&b'[') {
        return None;
    }
    let mut i = at + 2;
    while i < buf.len() && i - at < MAX_LEN {
        match buf[i] {
            // Parameter and intermediate bytes.
            0x20..=0x3f => i += 1,
            // Final byte.
            0x40..=0x7e => return Some(i + 1 - at),
            _ => return None,
        }
    }
    None
}

/// Where the text before `at` really ends: `at` itself, or the start of the
/// escape sequences that end exactly at `at`.
pub fn before_escapes(buf: &[u8], at: usize) -> usize {
    let mut end = at.min(buf.len());
    'outer: while end >= 3 && (0x40..=0x7e).contains(&buf[end - 1]) {
        let floor = end.saturating_sub(MAX_LEN);
        let mut i = end - 1;
        while i > floor {
            i -= 1;
            match buf[i] {
                b'[' if i > 0 && buf[i - 1] == ESC => {
                    end = i - 1;
                    continue 'outer;
                }
                0x20..=0x3f => {}
                _ => break,
            }
        }
        break;
    }
    end
}

/// True if an escape sequence ends right before `at`.
pub fn follows_escape(buf: &[u8], at: usize) -> bool {
    before_escapes(buf, at) != at
}

/// Remove every CSI sequence. Returns `None` when there is nothing to
/// remove, so the common case does not copy the line.
pub fn strip(buf: &[u8]) -> Option<Vec<u8>> {
    let first = memchr::memchr(ESC, buf)?;
    let mut out = Vec::with_capacity(buf.len());
    out.extend_from_slice(&buf[..first]);
    let mut i = first;
    let mut removed = false;
    while i < buf.len() {
        if let Some(len) = csi_len(buf, i) {
            i += len;
            removed = true;
        } else {
            out.push(buf[i]);
            i += 1;
        }
    }
    removed.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_and_strips_colour_codes() {
        let line = b"\x1b[2m10:02:11\x1b[0m \x1b[1;31mERROR\x1b[0m boom";
        assert_eq!(csi_len(line, 0), Some(4));
        assert_eq!(csi_len(line, 1), None);
        assert_eq!(strip(line).as_deref(), Some(&b"10:02:11 ERROR boom"[..]));
        assert_eq!(strip(b"no escapes here"), None);
        // A lone ESC, or one that never finishes, is left for the caller.
        assert_eq!(strip(b"a\x1bb"), None);
        assert_eq!(strip(b"a\x1b[12"), None);
    }

    #[test]
    fn looks_back_over_sequences() {
        let line = b"x \x1b[0m\x1b[31mERROR";
        assert_eq!(before_escapes(line, 11), 2);
        assert!(follows_escape(line, 11));
        // An ordinary `m` is not the end of a sequence.
        assert_eq!(before_escapes(b"warmERROR", 4), 4);
        assert_eq!(before_escapes(b"[31mERROR", 4), 4);
        assert_eq!(before_escapes(b"", 0), 0);
    }
}
