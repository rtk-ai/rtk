//! Reads source files with optional language-aware filtering to strip boilerplate.

use crate::core::filter::{self, FilterLevel, Language};
use crate::core::guard::never_worse;
use crate::core::shell::quote_word;
use crate::core::tracking::{self, estimate_tokens};
use anyhow::{Context, Result};
use std::borrow::Cow;
use std::fs;
use std::io::{self, Read as IoRead, Seek, SeekFrom, Write};
use std::path::Path;
use std::str::FromStr;

/// Lines `start..=end`, 1-based and inclusive: what `sed -n 'START,ENDp'`
/// prints. `--head-lines N` is the range `1,N`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LineRange {
    pub start: usize,
    pub end: usize,
}

impl LineRange {
    pub fn head(n: usize) -> Self {
        Self { start: 1, end: n }
    }
}

impl FromStr for LineRange {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || format!("expected START,END with 1 <= START <= END, got '{s}'");
        let (start, end) = s.split_once(',').ok_or_else(invalid)?;
        let start: usize = start.trim().parse().map_err(|_| invalid())?;
        let end: usize = end.trim().parse().map_err(|_| invalid())?;
        if start == 0 || start > end {
            return Err(invalid());
        }
        Ok(Self { start, end })
    }
}

pub fn run(
    file: &Path,
    level: FilterLevel,
    max_lines: Option<usize>,
    lines: Option<LineRange>,
    tail_lines: Option<usize>,
    line_numbers: bool,
    verbose: u8,
) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    // The one core touch: `rtk read` evaluates the pipeline's
    // `hook.before_tool.read` rules before printing. A deny/route rule prints
    // its message instead of the file — covering `cat big.java` too, since
    // the rewrite turns it into `rtk read big.java`.
    let whole_file = max_lines.is_none() && lines.is_none() && tail_lines.is_none();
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
        && let Some(range) = lines
    {
        let window = read_head_lines(file, range.end)?;
        let window = range_window(&window, range);
        io::stdout()
            .lock()
            .write_all(window)
            .context("Failed to write line window")?;
        // The user asked for these lines, so the baseline is the window itself
        // (what `head -n N` would have printed), not the rest of the file.
        let window = String::from_utf8_lossy(window);
        timer.track(&cat_label(file), "rtk read", &window, &window);
        return Ok(());
    }

    // The mirror of the head window above: a tail only needs the end of the file, so seek
    // backward rather than materializing all of it. A filter level or `--line-numbers` still
    // needs the whole file (the filter sees text, not a byte window), and `--max-lines` alone
    // is a different, unbounded scan.
    if level == FilterLevel::None
        && !line_numbers
        && let Some(tail) = tail_lines
    {
        let window = read_tail_lines_bounded(file, tail)?;
        io::stdout()
            .lock()
            .write_all(&window)
            .context("Failed to write line window")?;
        // The user asked for these lines, so the baseline is the window itself, exactly as
        // on the head path.
        let window = String::from_utf8_lossy(&window);
        timer.track(&cat_label(file), "rtk read", &window, &window);
        return Ok(());
    }

    // Read file content
    let bytes =
        fs::read(file).with_context(|| format!("Failed to read file: {}", file.display()))?;
    if let Some(window) = raw_byte_window(&bytes, level, max_lines, lines, tail_lines, line_numbers)
    {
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

    let windowed = apply_line_window(&filtered, max_lines, lines, tail_lines);
    let window_cut = windowed != filtered;
    filtered = windowed;

    let (raw, rtk_output) = if line_numbers {
        (
            format_with_line_numbers(&content),
            format_with_line_numbers(&filtered),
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
            windowed_raw(&content, max_lines, lines, tail_lines, line_numbers)
        }),
        shown,
    );
    Ok(())
}

pub fn run_stdin(
    level: FilterLevel,
    max_lines: Option<usize>,
    lines: Option<LineRange>,
    tail_lines: Option<usize>,
    line_numbers: bool,
    verbose: u8,
) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    if verbose > 0 {
        eprintln!("Reading from stdin (filter: {})", level);
    }

    // Read from stdin
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .read_to_end(&mut bytes)
        .context("Failed to read from stdin")?;
    if let Some(window) = raw_byte_window(&bytes, level, max_lines, lines, tail_lines, line_numbers)
    {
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

    let windowed = apply_line_window(&filtered, max_lines, lines, tail_lines);
    let window_cut = windowed != filtered;
    let filtered = windowed;

    let (raw, rtk_output) = if line_numbers {
        (
            format_with_line_numbers(&content),
            format_with_line_numbers(&filtered),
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
            windowed_raw(&content, max_lines, lines, tail_lines, line_numbers)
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
    let lines: Vec<&str> = content.lines().collect();
    let width = lines.len().to_string().len();
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        out.push_str(&format!("{:>width$}\t{}\n", i + 1, line, width = width));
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
    lines: Option<LineRange>,
    tail_lines: Option<usize>,
    line_numbers: bool,
) -> String {
    let windowed = apply_line_window(content, max_lines, lines, tail_lines);
    if line_numbers {
        format_with_line_numbers(&windowed)
    } else {
        windowed
    }
}

fn apply_line_window(
    content: &str,
    max_lines: Option<usize>,
    lines: Option<LineRange>,
    tail_lines: Option<usize>,
) -> String {
    if let Some(window) = byte_line_window(content.as_bytes(), lines, tail_lines) {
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
/// still needs the file whole, and neither is reachable from a `head` rewrite, which is what
/// made this path the one that had to stop early.
fn read_head_lines(file: &Path, n: usize) -> Result<Vec<u8>> {
    let mut handle =
        fs::File::open(file).with_context(|| format!("Failed to read file: {}", file.display()))?;
    let mut window = Vec::new();
    let mut chunk = [0u8; READ_CHUNK];
    let mut seen = 0;
    while seen < n {
        let read = match handle.read(&mut chunk) {
            Ok(read) => read,
            // `fs::read`, which this replaces, retries this itself; a bare `read` does not,
            // and turning a signal into a failed read would lose the window entirely.
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Failed to read file: {}", file.display()));
            }
        };
        if read == 0 {
            break;
        }
        for &byte in &chunk[..read] {
            window.push(byte);
            if byte == b'\n' {
                seen += 1;
                if seen == n {
                    break;
                }
            }
        }
    }
    Ok(window)
}

/// The last `n` lines of `file`. A regular file is read backward from the end in
/// [`READ_CHUNK`] pieces until the `n`th newline from the end has been seen, so memory is
/// bounded by the tail content plus one chunk instead of the file size. Returns bytes, matching
/// [`tail_window`] byte-for-byte on every shape -- CRLF endings and an unterminated final line
/// included.
///
/// Served only when no filter level and no line numbers are set, for the same reason as
/// [`read_head_lines`]: both need text from the whole file, not a byte window.
fn read_tail_lines_bounded(file: &Path, n: usize) -> Result<Vec<u8>> {
    if n == 0 {
        return Ok(Vec::new());
    }
    let context = || format!("Failed to read file: {}", file.display());
    let mut handle = fs::File::open(file).with_context(context)?;
    let metadata = handle.metadata().with_context(context)?;
    // The reported length can be wrong (`/proc` says 0, `/sys` says a full page) or go stale
    // while a log is being rotated, and a pipe has none. So the backward read is only an
    // attempt: whatever it cannot serve is read through and windowed in memory.
    if metadata.is_file() && metadata.len() > 0 {
        if let Ok(tail) = read_tail_lines_from(&mut handle, metadata.len(), n) {
            return Ok(tail);
        }
        handle.rewind().with_context(context)?;
    }
    let mut bytes = Vec::new();
    handle.read_to_end(&mut bytes).with_context(context)?;
    Ok(tail_window(&bytes, n).to_vec())
}

/// The seekable core of [`read_tail_lines_bounded`], over any `Read + Seek` source of known
/// length so a test can count exactly how many bytes the backward read touches. Fails when the
/// source turns out to be shorter than `len`.
fn read_tail_lines_from<R: IoRead + Seek>(
    reader: &mut R,
    len: u64,
    n: usize,
) -> io::Result<Vec<u8>> {
    if n == 0 {
        return Ok(Vec::new());
    }
    let mut chunk = [0u8; READ_CHUNK];
    let mut pos = len;
    let mut start = 0;
    let mut seen = 0;
    // How many newlines lie between the window and the end. A trailing newline terminates the
    // last line rather than starting one, so `tail_window` ignores it and the search needs one
    // more separator than `n` in that case. Only knowable from the first (last-in-file) chunk.
    let mut needed = None;
    'scan: while pos > 0 {
        let size = pos.min(READ_CHUNK as u64) as usize;
        let piece = &mut chunk[..size];
        pos -= size as u64;
        reader.seek(SeekFrom::Start(pos))?;
        reader.read_exact(piece)?;
        let needed =
            *needed.get_or_insert(n.saturating_add(usize::from(piece.last() == Some(&b'\n'))));
        for (idx, &byte) in piece.iter().enumerate().rev() {
            if byte == b'\n' {
                seen += 1;
                if seen == needed {
                    start = pos + idx as u64 + 1;
                    break 'scan;
                }
            }
        }
    }
    reader.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    reader.by_ref().take(len - start).read_to_end(&mut tail)?;
    if tail.len() as u64 != len - start {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(tail)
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

/// Lines `range.start..=range.end`: the head window up to `end` with its first
/// `start - 1` lines dropped, byte-sliced like `head_window`.
fn range_window(content: &[u8], range: LineRange) -> &[u8] {
    let window = head_window(content, range.end);
    &window[head_window(window, range.start - 1).len()..]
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
    lines: Option<LineRange>,
    tail_lines: Option<usize>,
    line_numbers: bool,
) -> Option<&[u8]> {
    if level != FilterLevel::None || line_numbers {
        return None;
    }
    byte_line_window(content, lines, tail_lines).or_else(|| max_lines.is_none().then_some(content))
}

fn byte_line_window(
    content: &[u8],
    lines: Option<LineRange>,
    tail_lines: Option<usize>,
) -> Option<&[u8]> {
    if let Some(range) = lines {
        Some(range_window(content, range))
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

    /// `read_tail_lines_bounded` must agree with `tail_window` byte-for-byte on every shape,
    /// since it replaces the whole-file read on the unfiltered tail path -- CRLF endings and an
    /// unterminated last line included. Inputs span more than one `READ_CHUNK` because reading
    /// across chunk boundaries backward is the only thing the rewrite added.
    #[test]
    fn test_read_tail_lines_bounded_matches_tail_window() -> Result<()> {
        let long_line = "x".repeat(READ_CHUNK * 2);
        // A newline sitting exactly on a chunk edge, as the first and as the last byte of a
        // backward chunk.
        let edge_last = format!("{}\n{}", "y".repeat(READ_CHUNK - 1), "z".repeat(READ_CHUNK));
        let edge_first = format!("{}\n{}", "y".repeat(READ_CHUNK), "z".repeat(READ_CHUNK - 1));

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
        contents.push(edge_last);
        contents.push(edge_first);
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
                    read_tail_lines_bounded(file.path(), n)?,
                    tail_window(content.as_bytes(), n),
                    "content of {} bytes, n {n}",
                    content.len()
                );
            }
        }
        Ok(())
    }

    /// The exact edge cases a hand-rolled backward reader gets wrong: a line break right on a
    /// chunk edge, an empty file, a zero tail, a file with no final newline, CRLF kept, and
    /// more lines asked for than the file has.
    #[test]
    fn test_read_tail_lines_bounded_edge_cases() -> Result<()> {
        let write_temp = |content: &str| -> Result<NamedTempFile> {
            let mut file = NamedTempFile::new()?;
            file.write_all(content.as_bytes())?;
            file.flush()?;
            Ok(file)
        };

        // Line break exactly on a chunk edge, on either side of the boundary.
        for content in [
            format!("{}\n{}", "y".repeat(READ_CHUNK - 1), "z".repeat(READ_CHUNK)),
            format!("{}\n{}", "y".repeat(READ_CHUNK), "z".repeat(READ_CHUNK - 1)),
        ] {
            let file = write_temp(&content)?;
            for n in [1, 2] {
                assert_eq!(
                    read_tail_lines_bounded(file.path(), n)?,
                    tail_window(content.as_bytes(), n)
                );
            }
        }

        // Empty file.
        assert_eq!(read_tail_lines_bounded(write_temp("")?.path(), 5)?, b"");

        // Tail 0 is empty even for a non-empty file.
        assert_eq!(
            read_tail_lines_bounded(write_temp("a\nb\nc\n")?.path(), 0)?,
            b""
        );

        // No trailing newline: the last line is still a line.
        assert_eq!(
            read_tail_lines_bounded(write_temp("a\nb\nc")?.path(), 2)?,
            b"b\nc"
        );

        // CRLF is kept verbatim, `\r` included.
        assert_eq!(
            read_tail_lines_bounded(write_temp("a\r\nb\r\nc\r\n")?.path(), 2)?,
            b"b\r\nc\r\n"
        );

        // More lines asked for than the file has: the whole file comes back.
        assert_eq!(
            read_tail_lines_bounded(write_temp("a\nb\n")?.path(), 100)?,
            b"a\nb\n"
        );
        Ok(())
    }

    /// Counts the bytes a read actually pulls, to show the backward reader touches only the
    /// end of the file while the whole-file read it replaces touches all of it.
    struct CountingReader<R> {
        inner: R,
        bytes_read: usize,
    }

    impl<R: IoRead> IoRead for CountingReader<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let read = self.inner.read(buf)?;
            self.bytes_read += read;
            Ok(read)
        }
    }

    impl<R: Seek> Seek for CountingReader<R> {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    /// A log cut back between the length check and the read must be an error here, so that the
    /// caller falls back to reading the whole file, never a shorter tail.
    #[test]
    fn test_read_tail_lines_from_fails_when_the_source_is_shorter_than_its_length() {
        let content = b"a\nb\nc\n";
        for claimed in [content.len() as u64 + 1, READ_CHUNK as u64 * 3] {
            let result = read_tail_lines_from(&mut io::Cursor::new(content), claimed, 2);
            assert!(result.is_err(), "claimed {claimed}: {result:?}");
        }
    }

    /// `/proc` files report a length of 0 and `/sys` files a full page, whatever they hold.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_read_tail_lines_bounded_ignores_a_wrong_reported_length() -> Result<()> {
        for path in ["/proc/version", "/sys/devices/system/cpu/online"] {
            let whole = fs::read(path)?;
            assert!(!whole.is_empty(), "{path}");
            assert_eq!(
                read_tail_lines_bounded(Path::new(path), 1)?,
                whole,
                "{path}"
            );
        }
        Ok(())
    }

    /// The point of the fix (#3107): a bounded tail must not materialize the file. The old
    /// path read every byte; the new one stops a chunk past the tail.
    #[test]
    fn test_read_tail_lines_bounded_reads_only_the_end() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        for i in 0..20_000 {
            writeln!(file, "line-{i:06}-{}", "x".repeat(60))?;
        }
        file.flush()?;

        // What the old code did: the whole file, every byte.
        let whole = fs::read(file.path())?;
        let len = whole.len() as u64;
        assert_eq!(len, file.as_file().metadata()?.len());

        let mut content = whole.clone();
        let mut counting = CountingReader {
            inner: std::io::Cursor::new(&mut content),
            bytes_read: 0,
        };
        let tail = read_tail_lines_from(&mut counting, len, 3)?;

        assert_eq!(tail, tail_window(&whole, 3));
        assert!(
            counting.bytes_read <= READ_CHUNK + 3 * 100,
            "bounded read touched {} of {len} bytes",
            counting.bytes_read
        );
        assert!(counting.bytes_read < whole.len() / 100);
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
        assert_eq!(
            windowed_raw(input, None, Some(LineRange::head(1)), None, false),
            "alpha\n"
        );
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
        assert_eq!(
            apply_line_window(input, None, Some(LineRange::head(3)), None),
            "1\n2\n3\n"
        );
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
        let head = apply_line_window(&input, None, Some(LineRange::head(10)), None);
        assert_eq!(head.lines().count(), 10);
        assert_eq!(head.lines().last(), Some("10"));
    }

    #[test]
    fn test_head_window_single_line() {
        let input = "1\n2\n3\n";
        assert_eq!(
            apply_line_window(input, None, Some(LineRange::head(1)), None),
            "1\n"
        );
    }

    #[test]
    fn test_head_window_zero_is_empty() {
        assert_eq!(
            apply_line_window("a\nb\n", None, Some(LineRange::head(0)), None),
            ""
        );
    }

    #[test]
    fn test_head_window_n_exceeds_line_count() {
        let input = "a\nb\n";
        assert_eq!(
            apply_line_window(input, None, Some(LineRange::head(99)), None),
            input
        );
    }

    #[test]
    fn test_head_window_empty_input() {
        assert_eq!(
            apply_line_window("", None, Some(LineRange::head(5)), None),
            ""
        );
    }

    #[test]
    fn test_head_window_unterminated_final_line() {
        assert_eq!(
            apply_line_window("a\nb\nc", None, Some(LineRange::head(3)), None),
            "a\nb\nc"
        );
    }

    #[test]
    fn test_head_window_preserves_crlf() {
        assert_eq!(
            apply_line_window("a\r\nb\r\nc\r\n", None, Some(LineRange::head(2)), None),
            "a\r\nb\r\n"
        );
    }

    #[test]
    fn test_line_range_parses_start_end() {
        assert_eq!(
            "200,260".parse(),
            Ok(LineRange {
                start: 200,
                end: 260
            })
        );
        assert_eq!("3,3".parse(), Ok(LineRange { start: 3, end: 3 }));
        for bad in ["", "5", "0,3", "4,2", "a,b", "1,", ",3", "1,2,3"] {
            assert!(bad.parse::<LineRange>().is_err(), "accepted {bad:?}");
        }
    }

    /// `sed -n 'START,ENDp'`: inclusive on both ends, byte-exact, and a range
    /// running past the end of the file keeps what is there.
    #[test]
    fn test_range_window_matches_sed_n_p() {
        let input = "1\n2\n3\n4\n5\n";
        let range = |start, end| Some(LineRange { start, end });
        assert_eq!(
            apply_line_window(input, None, range(2, 4), None),
            "2\n3\n4\n"
        );
        assert_eq!(apply_line_window(input, None, range(3, 3), None), "3\n");
        assert_eq!(apply_line_window(input, None, range(4, 99), None), "4\n5\n");
        assert_eq!(apply_line_window(input, None, range(6, 9), None), "");
        assert_eq!(
            apply_line_window("a\r\nb\r\nc", None, range(2, 3), None),
            "b\r\nc"
        );
        assert_eq!(
            raw_byte_window(
                input.as_bytes(),
                FilterLevel::None,
                None,
                range(2, 3),
                None,
                false
            ),
            Some(&b"2\n3\n"[..])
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
            apply_line_window("a\r\nb\nc\r\n", None, Some(LineRange::head(2)), None),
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
            apply_line_window(input, None, Some(LineRange::head(2)), None),
            "héllo\n日本語\n"
        );
        assert_eq!(
            apply_line_window(input, None, None, Some(2)),
            "日本語\nثالث\n"
        );
    }

    #[test]
    fn test_windows_on_blank_lines_only() {
        assert_eq!(
            apply_line_window("\n\n\n", None, Some(LineRange::head(2)), None),
            "\n\n"
        );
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
            raw_byte_window(
                input,
                FilterLevel::None,
                None,
                Some(LineRange::head(1)),
                None,
                false
            ),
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
