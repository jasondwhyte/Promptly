//! Limits on what a few bytes of output can cost.
//!
//! Whatever a server prints goes to the terminal library, which does what it
//! is told: eight bytes can ask for a character to be drawn 65,535 times, or
//! for a title of any length to be saved thousands of times over. [`Guard`]
//! reads the output on its way there and changes only what goes past a limit
//! no honest program reaches; everything else passes through byte for byte.
//! It follows the same rules as the library's parser (`vte`) for where a
//! sequence starts and ends, also when one is split between two reads.

use unicode_width::UnicodeWidthChar;

use crate::TermSize;

/// The longest window title let through, in bytes.
const MAX_TITLE: usize = 1024;

/// The longest link address let through, in bytes. Browsers stop at a few
/// thousand.
const MAX_LINK: usize = 8 * 1024;

/// The longest text a program may put on the clipboard, in bytes of base64.
const MAX_CLIPBOARD: usize = 8 * 1024 * 1024;

/// The longest any other operating system command (OSC) may be.
const MAX_OSC: usize = 64 * 1024;

/// How many zero-width characters, such as accents, one character may carry.
pub(crate) const MAX_MARKS: usize = 16;

const ESC: u8 = 0x1B;
const BEL: u8 = 0x07;
/// Cancels the sequence it is in, without a trace on screen.
const CAN: u8 = 0x18;
const SUB: u8 = 0x1A;

#[derive(Debug, Default)]
enum State {
    /// Text, and the strings the terminal library skips.
    #[default]
    Ground,
    /// After ESC, and whether an intermediate byte followed.
    Escape(bool),
    /// In a control sequence.
    Csi(Csi),
    /// In an operating system command.
    Osc(Osc),
}

#[derive(Debug, Default)]
struct Csi {
    /// The first parameter so far.
    count: u32,
    past_first: bool,
    /// It has a private marker or an intermediate byte, so its last byte
    /// means something else than it does alone.
    other: bool,
}

#[derive(Debug, Default)]
struct Osc {
    /// Its number, the part before the first `;`.
    number: Vec<u8>,
    /// Bytes after the number.
    len: usize,
    in_text: bool,
    /// Past its limit: the rest is left out.
    full: bool,
    /// The terminal library has been told it ended.
    closed: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Guard {
    state: State,
    /// The bytes so far of a character that is more than one byte long.
    partial: Vec<u8>,
    /// Zero-width characters let through since the last other one.
    marks: usize,
    /// The last character let through takes up no room.
    after_mark: bool,
    /// In a string the terminal library skips, so its letters are not text
    /// an accent could go on.
    skipping: bool,
}

impl Guard {
    /// Pass `bytes` on to `out`, within the limits for a screen of `size`.
    pub fn filter(&mut self, bytes: &[u8], size: TermSize, out: &mut Vec<u8>) {
        let mut rest = bytes;
        while let Some(&byte) = rest.first() {
            // Plain text, by far the most of it, goes in one piece.
            if matches!(self.state, State::Ground) && self.partial.is_empty() {
                let plain = rest
                    .iter()
                    .position(|&b| b == ESC || b >= 0x80)
                    .unwrap_or(rest.len());
                if plain > 0 {
                    let (text, after) = rest.split_at(plain);
                    if text.iter().any(|b| (0x20..0x7F).contains(b)) {
                        self.letter();
                    }
                    if text.iter().any(|b| matches!(*b, CAN | SUB)) {
                        self.skipping = false;
                    }
                    out.extend_from_slice(text);
                    rest = after;
                    continue;
                }
            }
            self.byte(byte, size, out);
            rest = &rest[1..];
        }
    }

    /// A character that accents can go on was let through.
    fn letter(&mut self) {
        if !self.skipping {
            self.marks = 0;
            self.after_mark = false;
        }
    }

    fn byte(&mut self, byte: u8, size: TermSize, out: &mut Vec<u8>) {
        match &mut self.state {
            State::Ground => self.ground(byte, out),
            State::Escape(intermediate) => {
                out.push(byte);
                match byte {
                    ESC => *intermediate = false,
                    CAN | SUB => self.state = State::Ground,
                    0x20..=0x2F => *intermediate = true,
                    b'[' if !*intermediate => self.state = State::Csi(Csi::default()),
                    b']' if !*intermediate => self.state = State::Osc(Osc::default()),
                    b'P' | b'X' | b'^' | b'_' if !*intermediate => {
                        self.skipping = true;
                        self.state = State::Ground;
                    }
                    0x30..=0x7E => self.state = State::Ground,
                    _ => {}
                }
            }
            State::Csi(csi) => match byte {
                ESC => {
                    out.push(byte);
                    self.state = State::Escape(false);
                }
                CAN | SUB => {
                    out.push(byte);
                    self.state = State::Ground;
                }
                0x40..=0x7E => {
                    let max = match byte {
                        _ if csi.other => None,
                        // Repeat the last character. An accent has nothing
                        // more to give; the rest fill the screen at most.
                        b'b' if self.after_mark => Some(0),
                        b'b' => Some(size.cells()),
                        // Move by tab stops, which a program can take away.
                        b'I' | b'Z' => Some(usize::from(size.cols)),
                        _ => None,
                    };
                    match max {
                        Some(0) => out.push(CAN),
                        Some(max) if csi.count as usize > max => {
                            out.push(CAN);
                            out.extend_from_slice(format!("\x1b[{max}").as_bytes());
                            out.push(byte);
                        }
                        _ => out.push(byte),
                    }
                    self.state = State::Ground;
                }
                _ => {
                    match byte {
                        b'0'..=b'9' if !csi.past_first => {
                            let digit = u32::from(byte - b'0');
                            csi.count = csi.count.saturating_mul(10).saturating_add(digit);
                        }
                        b':' | b';' => csi.past_first = true,
                        0x20..=0x2F | 0x3C..=0x3F => csi.other = true,
                        _ => {}
                    }
                    out.push(byte);
                }
            },
            State::Osc(osc) => match byte {
                BEL | ESC | CAN | SUB => {
                    if !(osc.closed && byte == BEL) {
                        out.push(byte);
                    }
                    self.state = if byte == ESC {
                        State::Escape(false)
                    } else {
                        State::Ground
                    };
                }
                _ => osc.byte(byte, out),
            },
        }
    }

    fn ground(&mut self, byte: u8, out: &mut Vec<u8>) {
        if !self.partial.is_empty() {
            if byte & 0xC0 == 0x80 {
                self.partial.push(byte);
                match std::str::from_utf8(&self.partial) {
                    Ok(s) => {
                        let width = s.chars().next().and_then(|c| c.width());
                        let keep = match width {
                            Some(0) => {
                                self.after_mark = true;
                                self.marks += 1;
                                self.marks <= MAX_MARKS
                            }
                            Some(_) => {
                                self.letter();
                                true
                            }
                            // A control character, which is not drawn.
                            None => true,
                        };
                        if keep {
                            out.extend_from_slice(&self.partial);
                        }
                        self.partial.clear();
                    }
                    // More of it to come.
                    Err(e) if e.error_len().is_none() => {}
                    Err(_) => out.append(&mut self.partial),
                }
                return;
            }
            // Cut short: not a character, and the parser says so.
            out.append(&mut self.partial);
        }
        match byte {
            ESC => {
                out.push(byte);
                self.skipping = false;
                self.state = State::Escape(false);
            }
            0xC2..=0xF4 => self.partial.push(byte),
            _ => {
                match byte {
                    0x20..0x7F => self.letter(),
                    CAN | SUB => self.skipping = false,
                    _ => {}
                }
                out.push(byte);
            }
        }
    }
}

impl Osc {
    /// One byte of the command, which is not its end.
    fn byte(&mut self, byte: u8, out: &mut Vec<u8>) {
        if self.full {
            return;
        }
        if !self.in_text {
            if byte == b';' {
                self.in_text = true;
            } else if self.number.len() < 8 {
                self.number.push(byte);
            }
        }
        self.len += 1;
        let max = match self.number.as_slice() {
            b"0" | b"1" | b"2" => MAX_TITLE,
            b"8" => MAX_LINK,
            b"52" => MAX_CLIPBOARD,
            _ => MAX_OSC,
        };
        if self.len <= max {
            out.push(byte);
            return;
        }
        match self.number.as_slice() {
            // A title is cut short, between two characters.
            b"0" | b"1" | b"2" => {
                if byte & 0xC0 == 0x80 && self.len < max + 4 {
                    out.push(byte);
                } else {
                    self.full = true;
                }
            }
            // Half an address leads somewhere else, so the link ends before
            // any text can carry it.
            b"8" => {
                out.extend_from_slice(b"\x07\x1b]8;;\x07");
                self.full = true;
                self.closed = true;
            }
            // Not valid text any more, so the terminal ignores it.
            _ => {
                out.push(0xFF);
                self.full = true;
            }
        }
    }
}

/// A title as it may be shown: at most 256 characters, none of them
/// invisible or able to turn the text around, which could make one server's
/// tab read as another's.
pub(crate) fn clean_title(title: &str) -> String {
    title.chars().filter(|c| !disguises(*c)).take(256).collect()
}

/// Characters that change how text around them reads without being seen. The
/// joiners (U+200C and U+200D) stay: emoji and several scripts need them.
fn disguises(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{AD}'
            | '\u{61C}'
            | '\u{180E}'
            | '\u{200B}'
            | '\u{200E}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E007F}')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size() -> TermSize {
        TermSize::new(80, 24)
    }

    /// What comes out for `input`, in one piece and byte by byte.
    fn filtered(input: &[u8]) -> Vec<u8> {
        let mut whole = Vec::new();
        Guard::default().filter(input, size(), &mut whole);
        let mut split = Vec::new();
        let mut guard = Guard::default();
        for b in input {
            guard.filter(&[*b], size(), &mut split);
        }
        assert_eq!(whole, split, "split or not, the same");
        whole
    }

    #[test]
    fn ordinary_output_passes_unchanged() {
        for s in [
            "plain text\r\n\ttab\x07\x7f",
            "\x1b[1;38;5;12mcolour\x1b[0m \x1b[?1049h\x1b[2J\x1b[10;5H\x1b(B\x1b[!p",
            "-\x1b[79b\x1b[3I\x1b[2Z\x1b[b\x1b[0b",
            "\x1b]0;user@host: ~/ü\x07\x1b]2;x\x1b\\\x1b]8;id=a;https://example.com/a;b\x1b\\t\x1b]8;;\x1b\\",
            "\x1b]52;c;aGk=\x07\x1b]4;1;?\x07\x1b]133;A\x07",
            "\x1bPq#0;2;0;0;0~~\x1b\\\x1b_note\x1b\\",
            "héllo 日本 👩\u{200d}💻 e\u{301}\u{323}",
            "\x1b[?2026h\x1b[Hx\x1b[?2026l",
            "\x1b[999999999999;5H\x1b[>65535b\x1b[65535 b",
        ] {
            assert_eq!(filtered(s.as_bytes()), s.as_bytes(), "{s:?}");
        }
        // Broken text is the parser's to deal with.
        let broken = b"a\xffb\xe2\x82c\xf0\x9f\x1b[m\xc0\x80\xed\xa0\x80z";
        assert_eq!(filtered(broken), broken);
    }

    #[test]
    fn counts_stop_at_the_size_of_the_screen() {
        assert_eq!(filtered(b"x\x1b[65535b"), b"x\x1b[65535\x18\x1b[1920b");
        assert_eq!(filtered(b"x\x1b[4294967299;2b").last(), Some(&b'b'));
        assert_eq!(filtered(b"\x1b[65535Z"), b"\x1b[65535\x18\x1b[80Z");
        assert_eq!(filtered(b"\x1b[65535I"), b"\x1b[65535\x18\x1b[80I");
        // An accent is not repeated, onto one cell, at all.
        assert_eq!(
            filtered("e\u{301}\x1b[9b".as_bytes()),
            "e\u{301}\x1b[9\x18".as_bytes()
        );
        let after = filtered("e\u{301}\x1b_a\x1b\\\x1b[9b".as_bytes());
        assert!(after.ends_with(b"\x1b[9\x18"), "nor after a skipped string");
    }

    #[test]
    fn accents_stop_at_a_few_for_each_character() {
        let input = format!("a{}b\u{301}", "\u{301}".repeat(100));
        let want = format!("a{}b\u{301}", "\u{301}".repeat(MAX_MARKS));
        assert_eq!(filtered(input.as_bytes()), want.as_bytes());
        // Nothing but another character starts the count again.
        for between in [
            "\x1b[D\x1b[C",
            "\u{85}",
            "\x1b_skipped\x1b\\",
            "\x1bPq~\x18",
        ] {
            let input = format!("a{}", format!("{between}\u{301}").repeat(100));
            let out = String::from_utf8(filtered(input.as_bytes())).unwrap();
            assert_eq!(out.matches('\u{301}').count(), MAX_MARKS, "{between:?}");
        }
    }

    #[test]
    fn a_long_title_is_cut_between_characters() {
        let input = format!("\x1b]2;{}\x07after", "é".repeat(5000));
        let out = String::from_utf8(filtered(input.as_bytes())).expect("whole characters");
        assert!(out.len() < MAX_TITLE + 20);
        assert!(out.ends_with("é\x07after"));
    }

    #[test]
    fn a_link_that_is_too_long_is_no_link() {
        let input = format!("\x1b]8;;https://a/{}\x07text", "x".repeat(MAX_LINK));
        let out = String::from_utf8(filtered(input.as_bytes())).unwrap();
        assert!(out.ends_with("\x07\x1b]8;;\x07text"));
        assert_eq!(out.matches('\x07').count(), 2, "its own end rings no bell");
    }

    #[test]
    fn other_commands_that_go_on_and_on_are_spoiled() {
        for (start, max) in [("\x1b]1337;File=:", MAX_OSC), ("\x1b]52;c;", MAX_CLIPBOARD)] {
            let mut input = start.as_bytes().to_vec();
            input.resize(max * 2, b'A');
            input.extend_from_slice(b"\x1b\\ok");
            let mut out = Vec::new();
            Guard::default().filter(&input, size(), &mut out);
            assert!(out.len() < max + 20);
            assert!(out.ends_with(b"A\xff\x1b\\ok"));
        }
    }

    #[test]
    fn titles_lose_what_cannot_be_seen() {
        assert_eq!(
            clean_title("prod\u{202e}bd\u{200b}-1\u{85}\u{feff}"),
            "prodbd-1"
        );
        assert_eq!(clean_title("👩\u{200d}💻 ok"), "👩\u{200d}💻 ok");
        assert_eq!(clean_title(&"é".repeat(999)).chars().count(), 256);
    }
}
