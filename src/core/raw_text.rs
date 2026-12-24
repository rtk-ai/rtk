//! Text that keeps the bytes of output that is not UTF-8.
//!
//! What a search prints is the content of files, and a file holds any bytes. rtk's filters read
//! `&str`, and decoding for them loses those bytes: read through the console code page a byte `ff`
//! comes out as another character (#4822), and lossy UTF-8 leaves U+FFFD in its place. [`decode`]
//! gives each of them a stand-in character that parsing, grouping and capping carry like any
//! other, and [`encode`] turns the stand-ins back into the bytes.
//!
//! The stand-ins are the last 256 code points, U+10FF00 to U+10FFFF: private use, with no meaning
//! of their own. Text that does hold one is decoded as if its bytes were not UTF-8, so it comes
//! back as it was too.

use std::borrow::Cow;
use std::io::{self, IsTerminal, Write};

const FIRST_STAND_IN: u32 = 0x10_FF00;

/// The first UTF-8 byte of every stand-in: text without it holds none.
const LEAD_BYTE: u8 = 0xf4;

fn stand_in(byte: u8) -> char {
    char::from_u32(FIRST_STAND_IN + u32::from(byte)).unwrap_or(char::REPLACEMENT_CHARACTER)
}

fn byte_of(c: char) -> Option<u8> {
    u32::from(c)
        .checked_sub(FIRST_STAND_IN)
        .and_then(|byte| u8::try_from(byte).ok())
}

fn holds_stand_in(text: &str) -> bool {
    text.as_bytes().contains(&LEAD_BYTE) && text.chars().any(|c| byte_of(c).is_some())
}

/// `line`, without its newline. One that is not UTF-8 also keeps its `\r` as a stand-in, which
/// `str::lines` does not strip.
fn push_line(text: &mut String, line: &[u8]) {
    if let Ok(line) = std::str::from_utf8(line)
        && !holds_stand_in(line)
    {
        text.push_str(line);
        return;
    }
    let (body, cr) = match line.strip_suffix(b"\r") {
        Some(body) => (body, Some(stand_in(b'\r'))),
        None => (line, None),
    };
    for chunk in body.utf8_chunks() {
        for c in chunk.valid().chars() {
            if byte_of(c).is_some() {
                let mut utf8 = [0; 4];
                text.extend(c.encode_utf8(&mut utf8).bytes().map(stand_in));
            } else {
                text.push(c);
            }
        }
        text.extend(chunk.invalid().iter().copied().map(stand_in));
    }
    text.extend(cr);
}

/// `bytes` as text, each byte that is not UTF-8 as its stand-in. UTF-8 comes back unchanged.
pub fn decode(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len());
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        match line.strip_suffix(b"\n") {
            Some(line) => {
                push_line(&mut text, line);
                text.push('\n');
            }
            None => push_line(&mut text, line),
        }
    }
    text
}

/// [`decode`] for one line read without its newline. As `str::lines` does, it drops the `\r` a
/// line of UTF-8 ends with.
pub fn decode_line(line: &[u8]) -> String {
    let mut text = String::with_capacity(line.len());
    push_line(&mut text, line);
    if text.ends_with('\r') {
        text.pop();
    }
    text
}

/// The bytes [`decode`] read `text` from.
pub fn encode(text: &str) -> Cow<'_, [u8]> {
    if !holds_stand_in(text) {
        return Cow::Borrowed(text.as_bytes());
    }
    let mut bytes = Vec::with_capacity(text.len());
    let mut utf8 = [0; 4];
    for c in text.chars() {
        match byte_of(c) {
            Some(byte) => bytes.push(byte),
            None => bytes.extend_from_slice(c.encode_utf8(&mut utf8).as_bytes()),
        }
    }
    Cow::Owned(bytes)
}

/// How many bytes `text` prints as: a stand-in is four bytes long and prints as one.
pub fn printed_len(text: &str) -> usize {
    encode(text).len()
}

/// `text` for a reader that takes only UTF-8, U+FFFD where a byte is not.
pub fn lossy(text: &str) -> Cow<'_, str> {
    match encode(text) {
        Cow::Borrowed(_) => Cow::Borrowed(text),
        Cow::Owned(bytes) => Cow::Owned(String::from_utf8_lossy(&bytes).into_owned()),
    }
}

fn printable(text: &str, only_utf8: bool) -> Cow<'_, [u8]> {
    if !only_utf8 {
        return encode(text);
    }
    match lossy(text) {
        Cow::Borrowed(text) => Cow::Borrowed(text.as_bytes()),
        Cow::Owned(text) => Cow::Owned(text.into_bytes()),
    }
}

/// `text` as stdout takes it: its bytes, except on a Windows console, where writing anything but
/// UTF-8 is an error.
pub fn for_stdout(text: &str) -> Cow<'_, [u8]> {
    printable(text, cfg!(windows) && io::stdout().is_terminal())
}

/// Prints `text`, its bytes restored. A reader that closed the pipe has what it wanted.
pub fn print(text: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    match stdout
        .write_all(&for_stdout(text))
        .and_then(|()| stdout.flush())
    {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_byte_comes_back() {
        let all: Vec<u8> = (0..=255).collect();
        // Every pair, so each byte is seen before and after a newline, a `\r` and a lead byte.
        let pairs: Vec<u8> = (0..=255u8)
            .flat_map(|a| (0..=255u8).flat_map(move |b| [a, b]))
            .collect();
        let stand_ins = "a\u{10FF00}\u{10FF0D}\r\nb\u{10FFFF}\u{10FEFF}".as_bytes();
        for bytes in [
            &all[..],
            &pairs,
            stand_ins,
            b"caf\xe9 line\r\nplain\r\n",
            b"\xff",
            b"",
        ] {
            assert_eq!(encode(&decode(bytes)), bytes);
        }
    }

    #[test]
    fn utf8_is_left_as_it_is() {
        let text = "caf\u{e9}\r\n\u{1F600} \u{10FEFF}\n";
        assert_eq!(decode(text.as_bytes()), text);
        assert_eq!(printed_len(text), text.len());
        assert_eq!(lossy(text), text);
    }

    #[test]
    fn only_a_line_that_is_not_utf8_keeps_its_carriage_return() {
        let text = decode(b"caf\xe9\r\nplain\r\n");
        let lines: Vec<_> = text.lines().map(|l| encode(l).into_owned()).collect();
        assert_eq!(lines, [&b"caf\xe9\r"[..], b"plain"]);
        assert_eq!(encode(&decode_line(b"caf\xe9\r")), &b"caf\xe9\r"[..]);
        assert_eq!(decode_line(b"plain\r"), "plain");
    }

    #[test]
    fn a_reader_of_utf8_gets_a_replacement_character() {
        let text = decode(b"x\xffy");
        assert_eq!(printed_len(&text), 3);
        assert_eq!(lossy(&text), "x\u{FFFD}y");
        assert_eq!(printable(&text, true), "x\u{FFFD}y".as_bytes());
        assert_eq!(printable(&text, false), &b"x\xffy"[..]);
    }
}
