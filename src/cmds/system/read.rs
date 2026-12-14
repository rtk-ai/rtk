//! Reads source files with optional language-aware filtering to strip boilerplate.

use crate::core::filter::{self, FilterLevel, Language};
use crate::core::guard::never_worse;
use crate::core::shell::quote_word;
use crate::core::tracking::{self, estimate_tokens};
use anyhow::{Context, Result};
use std::borrow::Cow;
use std::fmt;
use std::fs;
use std::io::{self, Read as IoRead, Write};
use std::path::Path;
use std::str::FromStr;

/// Lines `first..=last` of the input, 1-based and inclusive like `sed -n 'A,Bp'`.
/// `last` is `None` for `A,$` (to the end of the input).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineRange {
    first: usize,
    last: Option<usize>,
}

impl FromStr for LineRange {
    type Err = String;

    /// Accepts `A`, `A,B` and `A,$`, the line addresses `sed -n` prints with.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        // Digits only: `usize` also parses `+5`, and sed reads `A,+N` as "N lines after A".
        let line = |text: &str| {
            Some(text)
                .filter(|text| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|text| text.parse::<usize>().ok())
                .filter(|&n| n >= 1)
                .ok_or_else(|| format!("'{text}' is not a line number (lines start at 1)"))
        };
        let (first, last) = match value.split_once(',') {
            None => {
                let first = line(value)?;
                (first, Some(first))
            }
            Some((first, "$")) => (line(first)?, None),
            Some((first, last)) => (line(first)?, Some(line(last)?)),
        };
        if last.is_some_and(|last| last < first) {
            return Err(format!("range ends before it starts: {value}"));
        }
        Ok(Self { first, last })
    }
}

/// The `--range` spelling [`LineRange::from_str`] reads back.
impl fmt::Display for LineRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.last {
            Some(last) if last == self.first => write!(f, "{}", self.first),
            Some(last) => write!(f, "{},{}", self.first, last),
            None => write!(f, "{},$", self.first),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    file: &Path,
    level: FilterLevel,
    max_lines: Option<usize>,
    head_lines: Option<usize>,
    tail_lines: Option<usize>,
    range: Option<LineRange>,
    line_numbers: bool,
    verbose: u8,
) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    // The one core touch: `rtk read` evaluates the pipeline's
    // `hook.before_tool.read` rules before printing. A deny/route rule prints
    // its message instead of the file — covering `cat big.java` too, since
    // the rewrite turns it into `rtk read big.java`.
    let whole_file =
        max_lines.is_none() && head_lines.is_none() && tail_lines.is_none() && range.is_none();
    if let Some(decision) = crate::core::pipeline_config::before_read_decision(file, whole_file) {
        println!("{}", decision.message);
        use std::io::Write;
        let _ = std::io::stdout().flush();
        std::process::exit(1);
    }

    if verbose > 0 {
        eprintln!("Reading: {} (filter: {})", file.display(), level);
    }

    // `head -n N` stops as soon as it has N lines. Reading the file whole first gives the same
    // answer on a regular file and no answer at all on a device node or a FIFO nobody closes,
    // which is reachable now that `head -n N` rewrites to this.
    if level == FilterLevel::None
        && !line_numbers
        && let Some(head) = head_lines
    {
        let window = read_head_lines(file, head)?;
        io::stdout()
            .lock()
            .write_all(&window)
            .context("Failed to write line window")?;
        // The user asked for these lines, so the baseline is the window itself
        // (what `head -n N` would have printed), not the rest of the file.
        let window = String::from_utf8_lossy(&window);
        timer.track(&cat_label(file), "rtk read", &window, &window);
        return Ok(());
    }

    // A range is cut from the file's own lines before anything else, so line A is the file's
    // line A whatever the filter level, and only lines up to B are ever read.
    let bytes = match range {
        Some(range) => fs::File::open(file)
            .and_then(|mut handle| read_line_range(&mut handle, range))
            .with_context(|| format!("Failed to read file: {}", file.display()))?,
        None => {
            fs::read(file).with_context(|| format!("Failed to read file: {}", file.display()))?
        }
    };
    let first_line = range.map_or(1, |range| range.first);
    if let Some(window) = raw_byte_window(
        &bytes,
        level,
        max_lines,
        head_lines,
        tail_lines,
        line_numbers,
    ) {
        io::stdout()
            .lock()
            .write_all(window)
            .context("Failed to write raw bytes")?;
        // A plain or windowed raw read is the baseline too: see `tracking_baseline`.
        let window = String::from_utf8_lossy(window);
        timer.track(&cat_label(file), "rtk read", &window, &window);
        return Ok(());
    }
    let content = String::from_utf8(bytes)
        .with_context(|| format!("Failed to decode file: {}", file.display()))?;

    // Detect language from extension
    let lang = file
        .extension()
        .and_then(|e| e.to_str())
        .map(Language::from_extension)
        .unwrap_or(Language::Unknown);

    if verbose > 1 {
        eprintln!("Detected language: {:?}", lang);
    }

    // Apply filter
    let filter = filter::get_filter(level);
    let mut filtered = filter.filter(&content, &lang);

    // Safety: if filter emptied a non-empty file, fall back to raw content
    if filtered.trim().is_empty() && !content.trim().is_empty() {
        eprintln!(
            "rtk: warning: filter produced empty output for {} ({} bytes), showing raw content",
            file.display(),
            content.len()
        );
        filtered = content.clone();
    }

    if verbose > 0 {
        let original_lines = content.lines().count();
        let filtered_lines = filtered.lines().count();
        let reduction = if original_lines > 0 {
            ((original_lines - filtered_lines) as f64 / original_lines as f64) * 100.0
        } else {
            0.0
        };
        eprintln!(
            "Lines: {} -> {} ({:.1}% reduction)",
            original_lines, filtered_lines, reduction
        );
    }

    let windowed = apply_line_window(&filtered, max_lines, head_lines, tail_lines);
    let window_cut = windowed != filtered;
    filtered = windowed;

    let (raw, rtk_output) = if line_numbers {
        (
            number_lines_from(&content, first_line),
            number_lines_from(&filtered, first_line),
        )
    } else {
        (content.clone(), filtered.clone())
    };
    let shown = never_worse(&raw, &rtk_output);
    print!("{}", shown);
    timer.track(
        &cat_label(file),
        "rtk read",
        &tracking_baseline(&raw, shown, window_cut, || {
            windowed_raw(&content, max_lines, head_lines, tail_lines, line_numbers)
        }),
        shown,
    );
    Ok(())
}

pub fn run_stdin(
    level: FilterLevel,
    max_lines: Option<usize>,
    head_lines: Option<usize>,
    tail_lines: Option<usize>,
    range: Option<LineRange>,
    line_numbers: bool,
    verbose: u8,
) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    if verbose > 0 {
        eprintln!("Reading from stdin (filter: {})", level);
    }

    // Read from stdin
    let bytes = match range {
        Some(range) => read_line_range(&mut io::stdin().lock(), range),
        None => {
            let mut bytes = Vec::new();
            io::stdin().lock().read_to_end(&mut bytes).map(|_| bytes)
        }
    }
    .context("Failed to read from stdin")?;
    let first_line = range.map_or(1, |range| range.first);
    if let Some(window) = raw_byte_window(
        &bytes,
        level,
        max_lines,
        head_lines,
        tail_lines,
        line_numbers,
    ) {
        io::stdout()
            .lock()
            .write_all(window)
            .context("Failed to write raw bytes")?;
        let window = String::from_utf8_lossy(window);
        timer.track("cat - (stdin)", "rtk read -", &window, &window);
        return Ok(());
    }
    let content = String::from_utf8(bytes).context("Failed to decode stdin")?;

    // No file extension, so use Unknown language
    let lang = Language::Unknown;

    if verbose > 1 {
        eprintln!("Language: {:?} (stdin has no extension)", lang);
    }

    // Apply filter
    let filter = filter::get_filter(level);
    let filtered = filter.filter(&content, &lang);

    if verbose > 0 {
        let original_lines = content.lines().count();
        let filtered_lines = filtered.lines().count();
        let reduction = if original_lines > 0 {
            ((original_lines - filtered_lines) as f64 / original_lines as f64) * 100.0
        } else {
            0.0
        };
        eprintln!(
            "Lines: {} -> {} ({:.1}% reduction)",
            original_lines, filtered_lines, reduction
        );
    }

    let windowed = apply_line_window(&filtered, max_lines, head_lines, tail_lines);
    let window_cut = windowed != filtered;
    let filtered = windowed;

    let (raw, rtk_output) = if line_numbers {
        (
            number_lines_from(&content, first_line),
            number_lines_from(&filtered, first_line),
        )
    } else {
        (content.clone(), filtered.clone())
    };
    let shown = never_worse(&raw, &rtk_output);
    print!("{}", shown);

    timer.track(
        "cat - (stdin)",
        "rtk read -",
        &tracking_baseline(&raw, shown, window_cut, || {
            windowed_raw(&content, max_lines, head_lines, tail_lines, line_numbers)
        }),
        shown,
    );
    Ok(())
}

/// The tracked command for reading `file`, with the path quoted as one word.
pub(crate) fn cat_label(file: &Path) -> String {
    format!("cat {}", quote_word(&file.to_string_lossy()))
}

fn format_with_line_numbers(content: &str) -> String {
    number_lines_from(content, 1)
}

/// Numbers `content` starting at `first`, so a `--range` window keeps the file's line numbers.
fn number_lines_from(content: &str, first: usize) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let width = (first + lines.len().saturating_sub(1)).to_string().len();
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        out.push_str(&format!("{:>width$}\t{}\n", first + i, line, width = width));
    }
    out
}

/// The raw side `timer.track` compares the shown output against.
///
/// `--max-lines`, `--head-lines` and `--tail-lines` are the user choosing to
/// see less of the file, not rtk compressing it, so a window the output was
/// cut to is applied to the baseline as well. Without this, one windowed read
/// of a large file books the whole unshown remainder as a saving.
///
/// The baseline must describe the same span as what was printed, or the row
/// books a saving that never happened (or a negative one). Three cases, in
/// order:
///
/// 1. `shown` is `raw` itself (`never_worse` fell back to the unfiltered
///    content): nothing was compressed, the baseline is what was shown.
/// 2. The window removed nothing from the filtered content (`window_cut` is
///    false, which covers the no-window read): the user would have read the
///    whole file, so the baseline is `raw` and the saving is the filter's.
/// 3. The window did cut: the baseline is the raw content cut to the same
///    window (`windowed_raw`), never smaller than `shown`, so a row cannot go
///    negative when the two sides truncate differently.
///
/// The windowed baseline is only ever recorded, never printed.
fn tracking_baseline<'a>(
    raw: &'a str,
    shown: &'a str,
    window_cut: bool,
    windowed_raw: impl FnOnce() -> String,
) -> Cow<'a, str> {
    if shown == raw || !window_cut {
        return Cow::Borrowed(raw);
    }
    let windowed = windowed_raw();
    if estimate_tokens(&windowed) < estimate_tokens(shown) {
        Cow::Borrowed(shown)
    } else {
        Cow::Owned(windowed)
    }
}

/// The raw content cut to the window the output was cut to, formatted the
/// way the output was: the baseline of case 3 in [`tracking_baseline`].
fn windowed_raw(
    content: &str,
    max_lines: Option<usize>,
    head_lines: Option<usize>,
    tail_lines: Option<usize>,
    line_numbers: bool,
) -> String {
    let windowed = apply_line_window(content, max_lines, head_lines, tail_lines);
    if line_numbers {
        format_with_line_numbers(&windowed)
    } else {
        windowed
    }
}

fn apply_line_window(
    content: &str,
    max_lines: Option<usize>,
    head_lines: Option<usize>,
    tail_lines: Option<usize>,
) -> String {
    if let Some(window) = byte_line_window(content.as_bytes(), head_lines, tail_lines) {
        return String::from_utf8_lossy(window).into_owned();
    }

    if let Some(max) = max_lines {
        return filter::smart_truncate(content, max);
    }

    content.to_string()
}

/// How much is pulled from the file at a time. Only the lines asked for are ever read, so the
/// chunk bounds how far past the `n`th newline that read can reach.
const READ_CHUNK: usize = 8192;

/// The first `n` newline-terminated lines of `file`, read in chunks and stopped at the `n`th
/// newline so an endless source is never read past what was asked for. Short input, or input
/// whose last line is unterminated, comes back whole, matching [`head_window`].
///
/// Only the unfiltered head window is served this way. A filter level or `--line-numbers`
/// still needs the file whole -- `--tail-lines` inherently so -- and none of those is reachable
/// from a `head` rewrite, which is what made this path the one that had to stop early.
fn read_head_lines(file: &Path, n: usize) -> Result<Vec<u8>> {
    // `last: Some(0)` reads nothing, but the file is still opened, so a missing one still fails.
    let range = LineRange {
        first: 1,
        last: Some(n),
    };
    fs::File::open(file)
        .and_then(|mut handle| read_line_range(&mut handle, range))
        .with_context(|| format!("Failed to read file: {}", file.display()))
}

/// Lines `range.first..=range.last` of `source`, byte for byte: what `sed -n 'A,Bp'` prints,
/// CRLF endings and an unterminated last line included. Read in chunks and stopped at line
/// B's newline, so a device node or a FIFO nobody closes still returns, and a large file is
/// not read past the window. `A,$` reads to the end.
fn read_line_range(source: &mut impl IoRead, range: LineRange) -> io::Result<Vec<u8>> {
    let past_last = |line: usize| range.last.is_some_and(|last| line > last);
    let mut window = Vec::new();
    let mut chunk = [0u8; READ_CHUNK];
    // The line the next byte read belongs to.
    let mut line = 1;
    while !past_last(line) {
        let read = match source.read(&mut chunk) {
            Ok(read) => read,
            // `fs::read`, which this replaces, retries this itself; a bare `read` does not,
            // and turning a signal into a failed read would lose the window entirely.
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if read == 0 {
            break;
        }
        for &byte in &chunk[..read] {
            if line >= range.first {
                window.push(byte);
            }
            if byte == b'\n' {
                line += 1;
                if past_last(line) {
                    break;
                }
            }
        }
    }
    Ok(window)
}

/// First `n` lines, sliced on byte offsets rather than round-tripped through
/// `lines()`, so CRLF endings and an unterminated final line survive verbatim.
/// `\n` is ASCII, so valid UTF-8 input also stays valid after slicing.
fn head_window(content: &[u8], n: usize) -> &[u8] {
    if n == 0 {
        return &[];
    }
    let mut seen = 0;
    for (idx, &byte) in content.iter().enumerate() {
        if byte == b'\n' {
            seen += 1;
            if seen == n {
                return &content[..=idx];
            }
        }
    }
    content
}

/// Last `n` lines, byte-sliced for the same fidelity reasons as `head_window`.
/// A trailing newline terminates the final line instead of starting a new one,
/// so it is excluded before counting separators backwards — otherwise `n` would
/// select one line too few for newline-terminated input.
fn tail_window(content: &[u8], n: usize) -> &[u8] {
    if n == 0 {
        return &[];
    }
    let search_end = match content.last() {
        Some(b'\n') => content.len() - 1,
        _ => content.len(),
    };
    let mut seen = 0;
    for idx in (0..search_end).rev() {
        if content[idx] == b'\n' {
            seen += 1;
            if seen == n {
                return &content[idx + 1..];
            }
        }
    }
    content
}

/// The slice to write out verbatim, or `None` when a later step needs a `&str`:
/// a filter level, line numbers, or `--max-lines` (counted on filtered text).
/// Head and tail windows slice on byte offsets, so they stay here, and so does a
/// plain read — that is what lets `rtk read` handle a file or a stdin stream that
/// is not valid UTF-8.
fn raw_byte_window(
    content: &[u8],
    level: FilterLevel,
    max_lines: Option<usize>,
    head_lines: Option<usize>,
    tail_lines: Option<usize>,
    line_numbers: bool,
) -> Option<&[u8]> {
    if level != FilterLevel::None || line_numbers {
        return None;
    }
    byte_line_window(content, head_lines, tail_lines)
        .or_else(|| max_lines.is_none().then_some(content))
}

fn byte_line_window(
    content: &[u8],
    head_lines: Option<usize>,
    tail_lines: Option<usize>,
) -> Option<&[u8]> {
    if let Some(head) = head_lines {
        Some(head_window(content, head))
    } else {
        tail_lines.map(|tail| tail_window(content, tail))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::test_isolation;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn cat_label_quotes_a_path_as_one_word() {
        assert_eq!(cat_label(Path::new("src/main.rs")), "cat src/main.rs");
        assert_eq!(cat_label(Path::new("my notes.txt")), "cat 'my notes.txt'");
    }

    /// `read_head_lines` must agree with `head_window` byte-for-byte on every shape, since it
    /// replaces it on the unfiltered path -- CRLF endings and an unterminated last line
    /// included.
    ///
    /// The inputs have to span more than one `READ_CHUNK`, because reading across chunks is
    /// the only thing the rewrite added: a set that all fits in the first chunk passes just as
    /// happily with the loop stopped after that chunk.
    #[test]
    fn test_read_head_lines_matches_head_window() -> Result<()> {
        let long_line = "x".repeat(READ_CHUNK * 2);
        // A newline sitting exactly on a chunk boundary, and on either side of it.
        let boundary = |at: usize| format!("{}\n{}\n", "y".repeat(at - 1), "z".repeat(100));

        let mut contents: Vec<String> = [
            "",
            "a",
            "a\n",
            "a\nb\nc\n",
            "a\nb\nc",
            "a\r\nb\r\nc\r\n",
            "\n\n\n",
        ]
        .iter()
        .map(|c| (*c).to_string())
        .collect();
        contents.push(long_line.clone());
        contents.push(format!("{long_line}\n"));
        contents.push(boundary(READ_CHUNK));
        contents.push(boundary(READ_CHUNK + 1));
        contents.push(boundary(READ_CHUNK - 1));
        // Many short lines over several chunks, so the Nth newline lands deep in.
        contents.push((0..4000).map(|i| format!("line {i}\n")).collect());
        // A CRLF straddling a chunk boundary: the `\r` and its `\n` must not come apart.
        contents.push(format!(
            "{}\r\n{}\r\n",
            "w".repeat(READ_CHUNK - 1),
            "v".repeat(50)
        ));

        for content in &contents {
            let mut file = NamedTempFile::new()?;
            file.write_all(content.as_bytes())?;
            file.flush()?;
            for n in [0, 1, 2, 3, 10, 1000, 4000] {
                assert_eq!(
                    read_head_lines(file.path(), n)?,
                    head_window(content.as_bytes(), n),
                    "content of {} bytes, n {n}",
                    content.len()
                );
            }
        }
        Ok(())
    }

    /// The point of reading in chunks: a source with no end still returns. A FIFO nobody ever
    /// closes stands in for the `/dev/urandom` case, which `head -n N` now rewrites to.
    #[cfg(unix)]
    #[test]
    fn test_read_head_lines_returns_from_an_endless_source() -> Result<()> {
        use std::io::Write as _;
        let dir = tempfile::tempdir()?;
        let fifo = dir.path().join("endless");
        // Shelled out rather than called through libc: `unsafe` is not allowed outside proxy
        // mode's signal handling.
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()?
                .success(),
            "mkfifo failed"
        );

        let writer_path = fifo.clone();
        let writer = std::thread::spawn(move || {
            let Ok(mut handle) = fs::OpenOptions::new().write(true).open(&writer_path) else {
                return;
            };
            // Never closes on its own: the read side has to stop itself.
            while handle.write_all(b"line\n").is_ok() {}
        });

        assert_eq!(read_head_lines(&fifo, 3)?, b"line\nline\nline\n");
        drop(writer);
        Ok(())
    }

    fn range(value: &str) -> LineRange {
        value.parse().expect("valid range")
    }

    /// What GNU `sed -n 'A,Bp'` prints, as a model the chunked reader is held to: each line
    /// keeps its own ending, and an unterminated last line stays unterminated.
    fn sed_print(content: &[u8], range: LineRange) -> Vec<u8> {
        content
            .split_inclusive(|&byte| byte == b'\n')
            .enumerate()
            .filter(|&(index, _)| {
                let line = index + 1;
                line >= range.first && range.last.is_none_or(|last| line <= last)
            })
            .flat_map(|(_, line)| line.iter().copied())
            .collect()
    }

    #[test]
    fn test_line_range_parses_sed_addresses() {
        assert_eq!(
            range("3"),
            LineRange {
                first: 3,
                last: Some(3)
            }
        );
        assert_eq!(
            range("2,5"),
            LineRange {
                first: 2,
                last: Some(5)
            }
        );
        assert_eq!(
            range("7,$"),
            LineRange {
                first: 7,
                last: None
            }
        );
        // sed reads leading zeros as decimal: `sed -n '05,010p'` prints lines 5 to 10.
        assert_eq!(range("05,010"), range("5,10"));
        assert_eq!(range("4,4"), range("4"));
    }

    #[test]
    fn test_line_range_rejects_what_sed_would_not_print_as_a_plain_range() {
        for value in [
            "",
            "0",
            "0,3",
            "3,0",
            "3,2",
            ",",
            "3,",
            ",3",
            "$",
            "$,3",
            "+3",
            "1,+5",
            "1,~2",
            " 1",
            "1 ",
            "1,2,3",
            "a",
            "1,$x",
            "-1",
            "99999999999999999999999",
        ] {
            assert!(
                value.parse::<LineRange>().is_err(),
                "{value:?} must not parse"
            );
        }
    }

    #[test]
    fn test_line_range_errors_name_the_problem() {
        let error = "0,3".parse::<LineRange>().unwrap_err();
        assert!(error.contains("lines start at 1"), "{error}");
        let error = "5,2".parse::<LineRange>().unwrap_err();
        assert!(error.contains("ends before it starts"), "{error}");
    }

    #[test]
    fn test_line_range_display_round_trips() {
        for value in ["1", "3", "2,5", "7,$", "1,$"] {
            assert_eq!(range(value).to_string(), value);
            assert_eq!(range(&range(value).to_string()), range(value));
        }
        assert_eq!(range("4,4").to_string(), "4");
    }

    /// Every edge `sed -n` has an answer for: an unterminated last line, a range starting
    /// past the end (empty), ending past the end, CRLF, an empty input, blank lines, `A,$`
    /// and a single line. Inputs span several `READ_CHUNK`s, as in the head test above.
    #[test]
    fn test_read_line_range_matches_sed_print() -> io::Result<()> {
        let long_line = "x".repeat(READ_CHUNK * 2);
        let mut contents: Vec<String> = [
            "",
            "a",
            "a\n",
            "a\nb\nc\n",
            "a\nb\nc",
            "a\r\nb\r\nc\r\n",
            "a\r\nb\r\nc",
            "\n\n\n",
            "a\nb\r\nc\n\nd",
        ]
        .iter()
        .map(|c| (*c).to_string())
        .collect();
        contents.push(format!("{long_line}\n{long_line}\nend"));
        contents.push(format!(
            "{}\n{}\n",
            "y".repeat(READ_CHUNK - 1),
            "z".repeat(10)
        ));
        contents.push(format!(
            "{}\r\n{}\r\n",
            "w".repeat(READ_CHUNK - 1),
            "v".repeat(10)
        ));
        contents.push((1..=4000).map(|i| format!("line {i}\n")).collect());

        let ranges = [
            "1",
            "2",
            "3",
            "4",
            "1,1",
            "1,2",
            "2,3",
            "3,3",
            "2,99",
            "9,12",
            "1,$",
            "2,$",
            "3,$",
            "4,$",
            "5,$",
            "3999,4001",
            "4000",
            "4000,$",
            "4001,$",
        ];
        for content in &contents {
            for value in ranges {
                let want = sed_print(content.as_bytes(), range(value));
                let got = read_line_range(&mut content.as_bytes(), range(value))?;
                assert_eq!(
                    got,
                    want,
                    "content of {} bytes, range {value}",
                    content.len()
                );
            }
        }
        Ok(())
    }

    #[test]
    fn test_read_line_range_keeps_non_utf8_bytes() -> io::Result<()> {
        let content: &[u8] = b"\xff\xfe\n\0x\r\nvalid\n\x80";
        assert_eq!(
            read_line_range(&mut &content[..], range("2,$"))?,
            b"\0x\r\nvalid\n\x80"
        );
        assert_eq!(
            read_line_range(&mut &content[..], range("1"))?,
            b"\xff\xfe\n"
        );
        Ok(())
    }

    /// A source that never ends, and fails the test if it is read far past line B.
    struct EndlessLines {
        served: usize,
    }

    impl IoRead for EndlessLines {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            assert!(
                self.served < 4 * READ_CHUNK,
                "read on long after the last line of the range"
            );
            let line = b"line\n";
            let n = buf.len() - buf.len() % line.len();
            for chunk in buf[..n].chunks_mut(line.len()) {
                chunk.copy_from_slice(line);
            }
            self.served += n;
            Ok(n)
        }
    }

    /// Like `head`, a bounded range stops once line B is read, so `/dev/urandom` or a FIFO
    /// nobody closes still returns.
    #[test]
    fn test_read_line_range_stops_after_the_last_line() -> io::Result<()> {
        let mut source = EndlessLines { served: 0 };
        assert_eq!(read_line_range(&mut source, range("2,3"))?, b"line\nline\n");
        let mut source = EndlessLines { served: 0 };
        assert_eq!(
            read_line_range(&mut source, range("2000,2001"))?,
            b"line\nline\n"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_run_range_returns_from_an_endless_fifo() -> Result<()> {
        use std::io::Write as _;
        let dir = tempfile::tempdir()?;
        let fifo = dir.path().join("endless");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()?
                .success(),
            "mkfifo failed"
        );
        let writer_path = fifo.clone();
        let writer = std::thread::spawn(move || {
            let Ok(mut handle) = fs::OpenOptions::new().write(true).open(&writer_path) else {
                return;
            };
            while handle.write_all(b"line\n").is_ok() {}
        });
        let window =
            fs::File::open(&fifo).and_then(|mut f| read_line_range(&mut f, range("3,4")))?;
        assert_eq!(window, b"line\nline\n");
        drop(writer);
        Ok(())
    }

    #[test]
    fn test_number_lines_from_keeps_the_file_line_numbers() {
        assert_eq!(
            number_lines_from("a\nb\n", 1),
            format_with_line_numbers("a\nb\n")
        );
        assert_eq!(number_lines_from("x\ny\n", 9), " 9\tx\n10\ty\n");
        assert_eq!(number_lines_from("x\n", 120), "120\tx\n");
        assert_eq!(number_lines_from("", 5), "");
    }

    /// A range is cut before filtering, so a filter level and line numbers run on the window.
    #[test]
    fn test_run_range_with_filter_level_does_not_fail() -> Result<()> {
        let mut file = NamedTempFile::with_suffix(".rs")?;
        write!(file, "// a\nfn a() {{}}\n// b\nfn b() {{}}\n")?;
        run(
            file.path(),
            FilterLevel::Minimal,
            None,
            None,
            None,
            Some(range("2,3")),
            true,
            0,
        )?;
        Ok(())
    }

    #[test]
    fn test_read_rust_file() -> Result<()> {
        let mut file = NamedTempFile::with_suffix(".rs")?;
        writeln!(
            file,
            r#"// Comment
fn main() {{
    println!("Hello");
}}"#
        )?;

        // Just verify it doesn't panic
        run(
            file.path(),
            FilterLevel::Minimal,
            None,
            None,
            None,
            None,
            false,
            0,
        )?;
        Ok(())
    }

    #[test]
    fn test_stdin_support_signature() {
        // Test that run_stdin has correct signature and compiles
        // We don't actually run it because it would hang waiting for stdin
        // Compile-time verification that the function exists with correct signature
    }

    // What a windowed read books as its raw side (#2805/#1045): the cases are
    // documented on `tracking_baseline`.

    #[test]
    fn test_tracking_baseline_shown_raw_books_no_saving() {
        let raw = "alpha\nbravo\n";
        let baseline = tracking_baseline(raw, raw, true, || "alpha\n[1 more lines]\n".into());

        assert!(matches!(baseline, Cow::Borrowed(_)));
        assert_eq!(baseline, raw);
    }

    #[test]
    fn test_tracking_baseline_window_that_cut_nothing_borrows_raw() {
        let raw = "// comment\nalpha\nbravo\n";
        let shown = "alpha\nbravo\n";
        let baseline = tracking_baseline(raw, shown, false, || unreachable!("no window"));

        assert!(matches!(baseline, Cow::Borrowed(_)));
        assert_eq!(baseline, raw);
    }

    #[test]
    fn test_tracking_baseline_without_a_window_borrows_raw() {
        let raw = format_with_line_numbers("alpha\nbravo\n");
        let shown = format_with_line_numbers("alpha\n");
        let baseline = tracking_baseline(&raw, &shown, false, || unreachable!("no window"));

        assert!(matches!(baseline, Cow::Borrowed(_)));
        assert_eq!(baseline, raw);
    }

    #[test]
    fn test_tracking_baseline_cut_window_is_the_windowed_raw() {
        let raw = "alpha\nbravo\ncharlie\ndelta\n";
        let shown = "charlie\ndelta\n";
        let baseline = tracking_baseline(raw, shown, true, || {
            windowed_raw(raw, None, None, Some(2), false)
        });

        assert_eq!(baseline, "charlie\ndelta\n");
    }

    #[test]
    fn test_tracking_baseline_cut_window_never_goes_below_shown() {
        let raw = "alpha\nbravo\ncharlie\ndelta\n";
        let shown = "a much longer shown line than the window\nand another one\n";
        let baseline = tracking_baseline(raw, shown, true, || "alpha\n".into());

        assert_eq!(baseline, shown);
    }

    #[test]
    fn test_windowed_raw_max_lines_windows_the_raw_side() {
        let input = "alpha\nbravo\ncharlie\ndelta\n";
        let baseline = windowed_raw(input, Some(2), None, None, false);

        assert!(baseline.starts_with("alpha\n"));
        assert!(baseline.contains("more lines"));
        assert!(!baseline.contains("bravo"));
        assert!(!baseline.contains("charlie"));
    }

    #[test]
    fn test_windowed_raw_head_lines_windows_the_raw_side() {
        let input = "alpha\nbravo\ncharlie\ndelta\n";
        assert_eq!(windowed_raw(input, None, Some(1), None, false), "alpha\n");
    }

    #[test]
    fn test_windowed_raw_with_line_numbers_numbers_the_window() {
        let input = "alpha\nbravo\ncharlie\ndelta\n";
        let baseline = windowed_raw(input, None, None, Some(2), true);

        assert_eq!(baseline, format_with_line_numbers("charlie\ndelta\n"));
    }

    #[test]
    fn test_apply_line_window_tail_lines() {
        let input = "a\nb\nc\nd\n";
        let output = apply_line_window(input, None, None, Some(2));
        assert_eq!(output, "c\nd\n");
    }

    #[test]
    fn test_apply_line_window_tail_lines_no_trailing_newline() {
        let input = "a\nb\nc\nd";
        let output = apply_line_window(input, None, None, Some(2));
        assert_eq!(output, "c\nd");
    }

    #[test]
    fn test_head_window_matches_native_head() {
        let input = "1\n2\n3\n4\n5\n";
        assert_eq!(apply_line_window(input, None, Some(3), None), "1\n2\n3\n");
    }

    /// The defect this window exists to fix: `--max-lines N` keeps only about
    /// N/2 lines, so it could never stand in for `head -N`.
    #[test]
    fn test_head_window_keeps_all_n_lines_unlike_max_lines() {
        let input = (1..=200)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let head = apply_line_window(&input, None, Some(10), None);
        assert_eq!(head.lines().count(), 10);
        assert_eq!(head.lines().last(), Some("10"));
    }

    #[test]
    fn test_head_window_single_line() {
        let input = "1\n2\n3\n";
        assert_eq!(apply_line_window(input, None, Some(1), None), "1\n");
    }

    #[test]
    fn test_head_window_zero_is_empty() {
        assert_eq!(apply_line_window("a\nb\n", None, Some(0), None), "");
    }

    #[test]
    fn test_head_window_n_exceeds_line_count() {
        let input = "a\nb\n";
        assert_eq!(apply_line_window(input, None, Some(99), None), input);
    }

    #[test]
    fn test_head_window_empty_input() {
        assert_eq!(apply_line_window("", None, Some(5), None), "");
    }

    #[test]
    fn test_head_window_unterminated_final_line() {
        assert_eq!(apply_line_window("a\nb\nc", None, Some(3), None), "a\nb\nc");
    }

    #[test]
    fn test_head_window_preserves_crlf() {
        assert_eq!(
            apply_line_window("a\r\nb\r\nc\r\n", None, Some(2), None),
            "a\r\nb\r\n"
        );
    }

    #[test]
    fn test_tail_window_preserves_crlf() {
        assert_eq!(
            apply_line_window("a\r\nb\r\nc\r\n", None, None, Some(2)),
            "b\r\nc\r\n"
        );
    }

    /// Without discounting the terminal newline, counting separators backwards
    /// selects one line too few for newline-terminated input.
    #[test]
    fn test_tail_window_unterminated_single_line() {
        assert_eq!(apply_line_window("a\nb\nc", None, None, Some(1)), "c");
    }

    #[test]
    fn test_tail_window_n_exceeds_line_count() {
        let input = "a\nb\n";
        assert_eq!(apply_line_window(input, None, None, Some(99)), input);
    }

    #[test]
    fn test_tail_window_empty_input() {
        assert_eq!(apply_line_window("", None, None, Some(5)), "");
    }

    #[test]
    fn test_max_lines_zero_is_empty() {
        assert_eq!(apply_line_window("a\nb\nc\n", Some(0), None, None), "");
    }

    #[test]
    fn test_head_window_mixed_line_endings() {
        assert_eq!(
            apply_line_window("a\r\nb\nc\r\n", None, Some(2), None),
            "a\r\nb\n"
        );
    }

    #[test]
    fn test_tail_window_mixed_line_endings() {
        assert_eq!(
            apply_line_window("a\r\nb\nc\r\n", None, None, Some(2)),
            "b\nc\r\n"
        );
    }

    #[test]
    fn test_windows_preserve_multibyte_utf8() {
        let input = "héllo\n日本語\nثالث\n";
        assert_eq!(
            apply_line_window(input, None, Some(2), None),
            "héllo\n日本語\n"
        );
        assert_eq!(
            apply_line_window(input, None, None, Some(2)),
            "日本語\nثالث\n"
        );
    }

    #[test]
    fn test_windows_on_blank_lines_only() {
        assert_eq!(apply_line_window("\n\n\n", None, Some(2), None), "\n\n");
        assert_eq!(apply_line_window("\n\n\n", None, None, Some(2)), "\n\n");
    }

    #[test]
    fn test_tail_window_zero_is_empty() {
        assert_eq!(apply_line_window("a\nb\n", None, None, Some(0)), "");
    }

    #[test]
    fn test_apply_line_window_max_lines_still_works() {
        let input = "a\nb\nc\nd\n";
        let output = apply_line_window(input, Some(2), None, None);
        assert!(output.starts_with("a\n"));
        assert!(output.contains("more lines"));
    }

    #[test]
    fn test_raw_byte_window_passes_a_plain_read_through() {
        let input: &[u8] = b"alpha\nbravo\n";
        assert_eq!(
            raw_byte_window(input, FilterLevel::None, None, None, None, false),
            Some(input)
        );
    }

    #[test]
    fn test_raw_byte_window_declines_when_decoding_is_needed() {
        let input: &[u8] = b"alpha\nbravo\n";
        for (level, max_lines, line_numbers) in [
            (FilterLevel::Minimal, None, false),
            (FilterLevel::Aggressive, None, false),
            (FilterLevel::None, None, true),
            (FilterLevel::None, Some(1), false),
        ] {
            assert_eq!(
                raw_byte_window(input, level, max_lines, None, None, line_numbers),
                None
            );
        }
    }

    #[test]
    fn test_raw_byte_window_keeps_line_windows() {
        let input: &[u8] = b"alpha\nbravo\ncharlie\n";
        assert_eq!(
            raw_byte_window(input, FilterLevel::None, None, Some(1), None, false),
            Some(&b"alpha\n"[..])
        );
        assert_eq!(
            raw_byte_window(input, FilterLevel::None, None, None, Some(1), false),
            Some(&b"charlie\n"[..])
        );
    }

    #[test]
    #[ignore]
    fn test_read_two_valid_files_concatenated() {
        let mut f1 = NamedTempFile::with_suffix(".txt").unwrap();
        let mut f2 = NamedTempFile::with_suffix(".txt").unwrap();
        writeln!(f1, "alpha\nbravo").unwrap();
        writeln!(f2, "charlie\ndelta").unwrap();

        let output = test_isolation::rtk_command()
            .args([
                "read",
                &f1.path().to_string_lossy(),
                &f2.path().to_string_lossy(),
            ])
            .output()
            .expect("failed to run rtk read");

        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("alpha"), "first file content missing");
        assert!(stdout.contains("charlie"), "second file content missing");
    }

    #[test]
    #[ignore]
    fn test_read_valid_and_nonexistent() {
        let mut f1 = NamedTempFile::with_suffix(".txt").unwrap();
        writeln!(f1, "valid content").unwrap();

        let output = test_isolation::rtk_command()
            .args([
                "read",
                &f1.path().to_string_lossy(),
                "/tmp/rtk_nonexistent_file.txt",
            ])
            .output()
            .expect("failed to run rtk read");

        assert!(
            !output.status.success(),
            "should exit non-zero on missing file"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stdout.contains("valid content"),
            "valid file should still be printed"
        );
        assert!(
            stderr.contains("rtk_nonexistent_file"),
            "should report missing file on stderr"
        );
    }

    #[test]
    #[ignore]
    fn test_read_stdin_dedup_warning() {
        let output = test_isolation::rtk_command()
            .args(["read", "-", "-"])
            .stdin(std::process::Stdio::piped())
            .output()
            .expect("failed to run rtk read");

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("stdin specified more than once"),
            "should warn about duplicate stdin, got stderr: {}",
            stderr
        );
    }
}
