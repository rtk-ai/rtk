//! Shared search-output filter for `rtk grep` and `rtk rg`.
//!
//! Runs the agent's exact engine (grep or rg) — never substituting one for the other — and
//! compresses its output by grouping matches by file, capping, and teeing overflow.

use crate::core::arg_tokenizer::{self, Dialect, Flag, Grammar, Token, TokenKind, ValueSpec};
use crate::core::guard::never_worse;
use crate::core::shell::{display_args, with_args};
use crate::core::stream::{
    self, CappedCapture, FilterMode, RAW_CAP, StdinMode, StreamFilter,
    exec_capture_or_stream_stdin, exec_capture_unguarded, exec_stream_lines_stdin,
};
use crate::core::tracking;
use crate::core::utils::{ChildArgExt, resolved_command, strip_ansi};
use crate::core::{args_utils, config};
use anyhow::{Context, Result};
use regex::Regex;
use std::collections::BTreeMap;
use std::fmt::Write as FmtWrite;
use std::io::{self, IsTerminal, Write};
use std::ops::ControlFlow;
use std::process::Command;

/// Maximum bytes buffered for a single child stdout line before draining to `\n`.
/// Prevents multi-hundred-MiB minified single-line files from causing OOM.
const MAX_SEARCH_LINE_BYTES: usize = 256 * 1024;

/// Maximum bytes captured from child stderr (excess is drained to avoid pipe deadlock).
const SEARCH_STDERR_CAP: usize = 1024 * 1024;

/// Per-file overflow buffer cap for tee/recall hints.
const PER_FILE_TEE_CAP: usize = 64 * 1024;

/// Total overflow buffer cap across all tracked files' per-file tee buffers.
const TOTAL_PER_FILE_TEE_CAP: usize = 512 * 1024;

/// Total overflow buffer cap for skipped files' combined tee block.
const SKIPPED_TEE_CAP: usize = 512 * 1024;

const TEE_TRUNCATED_FOOTER: &str =
    "--- truncated: more matches omitted (run `rtk bypass ...` or narrow pattern) ---\n";

/// True if stdin is something the engine actually reads: a regular file, FIFO or socket --
/// ripgrep's own `is_readable_stdin` rule, and confirmed for both engines (`rg foo < file`
/// searches the file; `rg foo < /dev/null`, a character device, searches the cwd instead).
/// `!is_terminal()` is wider and wrongly matches that `/dev/null` case.
#[cfg(unix)]
fn stdin_is_readable() -> bool {
    use std::os::fd::AsFd;
    use std::os::unix::fs::FileTypeExt;
    std::io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map(std::fs::File::from)
        .and_then(|f| f.metadata())
        .map(|m| {
            let kind = m.file_type();
            kind.is_file() || kind.is_fifo() || kind.is_socket()
        })
        .unwrap_or(false)
}

/// KNOWN LIMITATION: no portable file-type check here, so Windows keeps the wider
/// `!is_terminal()` rule -- `rtk rg foo < NUL` still routes to the streaming path and drops
/// filenames there.
#[cfg(not(unix))]
fn stdin_is_readable() -> bool {
    !std::io::stdin().is_terminal()
}

/// Every grep/rg value-taking flag claims even a literal `--` as its value, unlike git/cargo --
/// verified against both engines for short and long, numeric- and file-typed flags alike.
const VALUE: ValueSpec = ValueSpec::value().claiming_dash_dash();

/// Which flags consume a value, transcribed per engine from that engine's own `--help`.
/// grep and rg only intersect -- 13 of ~50 entries -- and disagree outright on `-T`, `-r`,
/// `-E` and `--color`, so one merged table with per-flag exceptions misreads whichever engine
/// it wasn't written for. `-e`/`--regexp`'s value is routed to `patterns` downstream, not
/// `flags`; both tables still declare it, since this only answers "does the next token belong
/// to this flag".
///
/// grep's `--color[=WHEN]`/`--colour[=WHEN]` attach their value, so they never consume a
/// token and are not declared.
///
/// The boolean flags RTK checks for are declared too, each with the spellings its engine pairs,
/// so a check reads the pairing from the grammar: the output-shape flags
/// ([`GREP_FILE_LISTS`], [`GREP_SHAPES`]) and the help and version requests.
const GREP_GRAMMAR: Grammar =
    Grammar::new(Dialect::Posix, &[GREP_FILE_LISTS, GREP_FLAGS, GREP_SHAPES]);

/// grep's flags other than the output-shape ones.
const GREP_FLAGS: &[Flag] = &[
    AFTER_CONTEXT,
    BEFORE_CONTEXT,
    Flag::long("binary-files").takes(VALUE),
    CONTEXT,
    DEREFERENCE_RECURSIVE,
    Flag::pair("D", "devices").takes(VALUE),
    DIRECTORIES,
    Flag::long("exclude").takes(VALUE),
    Flag::long("exclude-dir").takes(VALUE),
    Flag::long("exclude-from").takes(VALUE),
    FILE,
    Flag::long("group-separator").takes(VALUE),
    GREP_HELP,
    Flag::long("include").takes(VALUE),
    Flag::long("label").takes(VALUE),
    LINE_NUMBER,
    Flag::pair("m", "max-count").takes(VALUE),
    GREP_NO_FILENAME,
    RECURSIVE,
    REGEXP,
    VERSION,
    WITH_FILENAME,
    // `-X` is grep's undocumented matcher selector, still accepted and still value-taking.
    Flag::short("X").takes(VALUE),
];

/// rg's grammar; see [`GREP_GRAMMAR`].
const RG_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[RG_FILE_LISTS, RG_FLAGS, RG_SHAPES]);

/// rg's flags other than the output-shape ones.
const RG_FLAGS: &[Flag] = &[
    AFTER_CONTEXT,
    BEFORE_CONTEXT,
    Flag::long("color").takes(VALUE),
    Flag::long("colors").takes(VALUE),
    CONTEXT,
    Flag::long("context-separator").takes(VALUE),
    Flag::long("dfa-size-limit").takes(VALUE),
    Flag::pair("E", "encoding").takes(VALUE),
    Flag::long("engine").takes(VALUE),
    Flag::long("field-context-separator").takes(VALUE),
    Flag::long("field-match-separator").takes(VALUE),
    FILE,
    Flag::long("generate").takes(VALUE),
    Flag::pair("g", "glob").takes(VALUE),
    RG_HELP,
    Flag::long("hostname-bin").takes(VALUE),
    Flag::long("hyperlink-format").takes(VALUE),
    Flag::long("iglob").takes(VALUE),
    Flag::long("ignore-file").takes(VALUE),
    LINE_NUMBER,
    Flag::pair("M", "max-columns").takes(VALUE),
    Flag::pair("m", "max-count").takes(VALUE),
    Flag::pair("d", "max-depth").takes(VALUE),
    Flag::long("max-filesize").takes(VALUE),
    RG_NO_FILENAME,
    NO_LINE_NUMBER,
    Flag::long("path-separator").takes(VALUE),
    Flag::long("pre").takes(VALUE),
    Flag::long("pre-glob").takes(VALUE),
    Flag::long("regex-size-limit").takes(VALUE),
    REGEXP,
    Flag::pair("r", "replace").takes(VALUE),
    Flag::long("sort").takes(VALUE),
    Flag::long("sortr").takes(VALUE),
    Flag::pair("j", "threads").takes(VALUE),
    Flag::pair("t", "type").takes(VALUE),
    Flag::long("type-add").takes(VALUE),
    Flag::long("type-clear").takes(VALUE),
    Flag::pair("T", "type-not").takes(VALUE),
    VERSION,
    WITH_FILENAME,
];

/// grep's file-list flags: every output line is one plain path (see [`is_bare_file_list`]).
const GREP_FILE_LISTS: &[Flag] = &[FILES_WITH_MATCHES, Flag::pair("L", "files-without-match")];

/// rg's file-list flags; `--files` lists what rg would search, with no pattern. rg's
/// `--files-without-match` has no short spelling: rg's `-L` is `--follow`.
const RG_FILE_LISTS: &[Flag] = &[
    Flag::long("files"),
    FILES_WITH_MATCHES,
    Flag::long("files-without-match"),
];

/// grep's other output-shape flags: the minimal or reshaped forms the agent already chose
/// (counts, offsets, NUL separators, `-q`), which RTK passes through (see
/// [`is_format_flag_token`]). `--initial-tab` pads and tabs every match line, so RTK's own
/// `-H --null -n` parse reads nothing back.
const GREP_SHAPES: &[Flag] = &[
    BYTE_OFFSET,
    COUNT,
    // rg's `-T` is `--type-not`.
    Flag::pair("T", "initial-tab"),
    Flag::pair("Z", "null"),
    // rg's `-z` is `--search-zip`.
    Flag::pair("z", "null-data"),
    ONLY_MATCHING,
    QUIET,
    // A second long spelling of `-q`/`--quiet`.
    Flag::long("silent"),
];

/// rg's other output-shape flags; see [`GREP_SHAPES`].
const RG_SHAPES: &[Flag] = &[
    BYTE_OFFSET,
    Flag::long("column"),
    COUNT,
    Flag::long("count-matches"),
    Flag::long("json"),
    // The tokenizer reads `-0` as a one-digit run, one `Short` token "0".
    Flag::pair("0", "null"),
    Flag::long("null-data"),
    ONLY_MATCHING,
    Flag::long("passthru"),
    QUIET,
    Flag::long("vimgrep"),
];

/// `-A`/`--after-context`, both engines.
const AFTER_CONTEXT: Flag = Flag::pair("A", "after-context").takes(VALUE);
/// `-B`/`--before-context`, both engines.
const BEFORE_CONTEXT: Flag = Flag::pair("B", "before-context").takes(VALUE);
/// `-C`/`--context`, both engines.
const CONTEXT: Flag = Flag::pair("C", "context").takes(VALUE);
/// `-e`/`--regexp`, both engines.
const REGEXP: Flag = Flag::pair("e", "regexp").takes(VALUE);
/// `-f`/`--file`, both engines.
const FILE: Flag = Flag::pair("f", "file").takes(VALUE);
/// `-H`/`--with-filename`, both engines.
const WITH_FILENAME: Flag = Flag::pair("H", "with-filename");
/// `-n`/`--line-number`, both engines.
const LINE_NUMBER: Flag = Flag::pair("n", "line-number");
/// grep's `-h`/`--no-filename`; rg's `-h` is `--help`.
const GREP_NO_FILENAME: Flag = Flag::pair("h", "no-filename");
/// rg's `-I`/`--no-filename`; grep's `-I` is `--binary-files=without-match`.
const RG_NO_FILENAME: Flag = Flag::pair("I", "no-filename");
/// rg's `-N`/`--no-line-number`; GNU grep has neither spelling.
const NO_LINE_NUMBER: Flag = Flag::pair("N", "no-line-number");
/// grep's `-r`/`--recursive`; rg's `-r` is `--replace`.
const RECURSIVE: Flag = Flag::pair("r", "recursive");
/// grep's `-d ACTION`/`--directories=ACTION`, ACTION being `read`, `recurse` or `skip`; rg's
/// `-d` is `--max-depth`.
const DIRECTORIES: Flag = Flag::pair("d", "directories").takes(VALUE);
/// grep's `-R`/`--dereference-recursive`.
const DEREFERENCE_RECURSIVE: Flag = Flag::pair("R", "dereference-recursive");
/// grep's `--help`, which has no short spelling: grep's `-h` is `--no-filename`.
const GREP_HELP: Flag = Flag::long("help");
/// rg's `-h`/`--help`.
const RG_HELP: Flag = Flag::pair("h", "help");
/// `-V`/`--version`, both engines.
const VERSION: Flag = Flag::pair("V", "version");
/// `-l`/`--files-with-matches`, both engines.
const FILES_WITH_MATCHES: Flag = Flag::pair("l", "files-with-matches");
/// `-b`/`--byte-offset`, both engines.
const BYTE_OFFSET: Flag = Flag::pair("b", "byte-offset");
/// `-c`/`--count`, both engines.
const COUNT: Flag = Flag::pair("c", "count");
/// `-o`/`--only-matching`, both engines.
const ONLY_MATCHING: Flag = Flag::pair("o", "only-matching");
/// `-q`/`--quiet`, both engines.
const QUIET: Flag = Flag::pair("q", "quiet");

/// rg accepts the attached spellings `-A=1`/`-e=PAT` and strips the `=` itself; GNU grep does
/// not ("invalid context length argument"), so only rg's is unwrapped. Attached only: a
/// separate-token value is the user's own text, and `rg -e '=='` must search for `==`.
fn unwrap_attached_value(engine: Engine, value: &str) -> &str {
    match engine {
        Engine::Rg => value.strip_prefix('=').unwrap_or(value),
        Engine::Grep => value,
    }
}

/// The module's single tokenizer entry point. Shared so a pre-check and `extract_pattern_path`
/// cannot classify the same argument differently. Every predicate below that takes an `engine`
/// asks about tokens this function read with that same engine: a flag one engine declares and
/// the other does not is never true of the other engine's tokens.
fn tokenize_search_args<'a, T: AsRef<str>>(args: &'a [T], engine: Engine) -> Vec<Token<'a>> {
    arg_tokenizer::tokenize_grammar(args, engine.grammar())
}

/// Unique, descriptive tee slug for a file's overflow matches. `idx` disambiguates
/// files within one grep; the tee filename's epoch handles separate runs.
fn grep_slug(idx: usize, path: &str) -> String {
    let cleaned: String = path
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let tail = &cleaned[cleaned.len().saturating_sub(32)..];
    format!("grep_{}_{}", idx, tail)
}

fn push_match_block_line(
    out: &mut String,
    path: &str,
    line_num: usize,
    is_match: bool,
    content: &str,
) {
    let sep = if is_match { ':' } else { '-' };
    out.push_str(path);
    out.push(sep);
    let _ = write!(out, "{line_num}");
    out.push(sep);
    out.push_str(content);
    out.push('\n');
}

/// Format a file's matches as `path<sep>line<sep>content`. Tee blocks use the
/// real (un-compacted) `path` so recovered lines stay openable.
fn match_block(path: &str, entries: &[(usize, bool, String)]) -> String {
    let mut s = String::new();
    for (line_num, is_match, content) in entries {
        push_match_block_line(&mut s, path, *line_num, *is_match, content);
    }
    s
}

/// Extracts `(patterns, paths, flags, has_format_flag, detected)` from the trailing args' tokens,
/// read with `engine`'s grammar ([`tokenize_search_args`]). `patterns` is the positional
/// pattern plus all `-e`/`--regexp` values (empty → error); `paths` is the remaining
/// positionals (empty → caller defaults to `["."]`); `flags` is everything else forwarded
/// verbatim; `has_format_flag`/`detected` ([`DetectedFlags`]) are computed from this same token
/// pass rather than a second scan over the reconstructed `flags` strings.
fn extract_pattern_path(
    tokens: &[Token<'_>],
    engine: Engine,
) -> (Vec<String>, Vec<String>, Vec<String>, bool, DetectedFlags) {
    let mut e_patterns: Vec<String> = Vec::new();
    let mut patterns_from_file = false;
    let mut positionals: Vec<String> = Vec::new();
    let mut flags: Vec<String> = Vec::new();
    let mut has_format_flag = false;
    // `None` until the user says either way; the last spelling wins, as both engines do.
    let mut show_file_flag: Option<bool> = None;
    let mut show_line_flag: Option<bool> = None;
    let mut recursive = false;
    let mut context = false;
    let mut i = 0;

    while i < tokens.len() {
        let t = &tokens[i];
        match t.kind {
            TokenKind::Long if t.is(&REGEXP) => {
                if let Some(v) = t.value(tokens) {
                    e_patterns.push(v.to_string());
                }
            }
            TokenKind::Long => {
                if t.is(&FILE) {
                    patterns_from_file = true;
                }
                if is_format_flag_token(engine, t) {
                    has_format_flag = true;
                }
                if is_show_file_token(t) {
                    show_file_flag = Some(true);
                }
                if recursion_set_by(engine, t, tokens) == Some(true) {
                    recursive = true;
                }
                if is_show_line_on_token(t) {
                    show_line_flag = Some(true);
                }
                // Neither negation is forwarded: RTK forces `-nH` so it can parse the output,
                // and the user's `--no-filename`/`--no-line-number` would win as the later
                // flag, leaving nothing parseable and forcing a second run of the whole search.
                if is_show_file_off_token(engine, t) {
                    show_file_flag = Some(false);
                    i += 1;
                    continue;
                }
                if is_show_line_off_token(engine, t) {
                    show_line_flag = Some(false);
                    i += 1;
                    continue;
                }
                if is_context_token(engine, t) {
                    context = true;
                }
                match t.attached {
                    Some(v) => flags.push(format!("--{}={v}", t.text)),
                    None => {
                        flags.push(format!("--{}", t.text));
                        if let Some(v) = t.value(tokens) {
                            flags.push(v.to_string());
                        }
                    }
                }
            }
            // A value consumed by a preceding flag is handled there instead.
            TokenKind::Positional if t.is_free_positional() => {
                positionals.push(t.text.to_string());
            }
            TokenKind::Short => {
                // A cluster's boolean prefix (e.g. "r" in "-rA") stays glued into one
                // flag string, matching how the user typed it; only the trailing
                // value-taking char (if any) and its value are their own tokens.
                let source = t.source_index;
                let start = i;
                while i + 1 < tokens.len()
                    && tokens[i + 1].kind == TokenKind::Short
                    && tokens[i + 1].source_index == source
                {
                    i += 1;
                }
                let cluster = &tokens[start..=i];
                if cluster.iter().any(|c| is_format_flag_token(engine, c)) {
                    has_format_flag = true;
                }
                // Letter by letter, so `-hH` and `-Hh` land where the engine lands them: the
                // later spelling wins.
                for c in cluster {
                    if is_show_file_token(c) {
                        show_file_flag = Some(true);
                    } else if is_show_file_off_token(engine, c) {
                        show_file_flag = Some(false);
                    }
                    if is_show_line_on_token(c) {
                        show_line_flag = Some(true);
                    } else if is_show_line_off_token(engine, c) {
                        show_line_flag = Some(false);
                    }
                    if recursion_set_by(engine, c, tokens) == Some(true) {
                        recursive = true;
                    }
                }
                if cluster.iter().any(|c| is_context_token(engine, c)) {
                    context = true;
                }
                let (bool_chars, value_char) = match cluster.split_last() {
                    Some((last, rest)) if last.value_spec().is_some() => (rest, Some(last)),
                    _ => (cluster, None),
                };

                // `-h` drops out of the cluster for the same reason as its long form: RTK
                // forces `-H` to parse the output and the user's later `-h` would win.
                let glued: String = bool_chars
                    .iter()
                    .filter(|c| {
                        !is_show_file_off_token(engine, c) && !is_show_line_off_token(engine, c)
                    })
                    .map(|c| c.text)
                    .collect();
                if !glued.is_empty() {
                    flags.push(format!("-{glued}"));
                }

                if let Some(vt) = value_char {
                    let value = match vt.attached {
                        Some(attached) => Some(unwrap_attached_value(engine, attached)),
                        None => vt.value(tokens),
                    };
                    if vt.is(&REGEXP) {
                        match value {
                            Some(v) => e_patterns.push(v.to_string()),
                            None => flags.push("-e".to_string()),
                        }
                    } else {
                        if vt.is(&FILE) {
                            patterns_from_file = true;
                        }
                        flags.push(format!("-{}", vt.text));
                        if let Some(v) = value {
                            flags.push(v.to_string());
                        }
                    }
                }
            }
            // DashDash itself carries nothing to emit — the `--` boundary is handled by the
            // tokenizer (everything after it already comes back as Positional).
            _ => {}
        }
        i += 1;
    }

    // `-e`/`--regexp` and `-f`/`--file` both supply the patterns, so every positional is a
    // path. Taking the first one as the pattern instead left `paths` empty, which made the
    // engine read stdin (a hang under an agent harness) or walk the cwd.
    let (patterns, paths) = if !e_patterns.is_empty() || patterns_from_file {
        (e_patterns, positionals)
    } else {
        let paths = positionals.iter().skip(1).cloned().collect();
        let patterns = positionals.into_iter().take(1).collect();
        (patterns, paths)
    };

    let detected = DetectedFlags {
        show_file: show_file_flag,
        show_line: show_line_flag.unwrap_or(false),
        recursive,
        context,
    };

    (patterns, paths, flags, has_format_flag, detected)
}

fn is_unparsed_line(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty() && trimmed != "--" && parse_match_line(line).is_none()
}

#[cfg(test)]
fn unparsed_signal(stdout: &str) -> usize {
    stdout.lines().filter(|line| is_unparsed_line(line)).count()
}

fn is_unsupported_parse_flag_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("unrecognized option")
        || lower.contains("invalid option")
        || lower.contains("illegal option")
}

fn grep_supports_flags(flags: &[&str]) -> bool {
    let mut cmd = resolved_command(Engine::Grep.bin());
    for f in flags {
        cmd.child_arg(f);
    }
    cmd.child_args(["-q", ""]);
    let Ok(out) = cmd.stdin(std::process::Stdio::null()).output() else {
        return true;
    };
    if out.status.code() == Some(2) {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if is_unsupported_parse_flag_stderr(&stderr) {
            return false;
        }
    }
    true
}

/// Run real grep so matches and the savings baseline match the agent's command;
/// rg is the fallback when grep is absent, rejects a flag, or `--type` is used.
/// The search engine the agent actually invoked. RTK runs this binary verbatim
/// and never substitutes one for the other.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Grep,
    Rg,
}

impl Engine {
    fn bin(self) -> &'static str {
        match self {
            Engine::Grep => "grep",
            Engine::Rg => "rg",
        }
    }

    pub fn label(self) -> &'static str {
        self.bin()
    }

    /// This engine's flag grammar.
    fn grammar(self) -> &'static Grammar {
        match self {
            Engine::Grep => &GREP_GRAMMAR,
            Engine::Rg => &RG_GRAMMAR,
        }
    }

    /// The flags whose every output line is one plain path.
    fn file_lists(self) -> &'static [Flag] {
        match self {
            Engine::Grep => GREP_FILE_LISTS,
            Engine::Rg => RG_FILE_LISTS,
        }
    }

    /// The output-shape flags other than the file lists.
    fn shapes(self) -> &'static [Flag] {
        match self {
            Engine::Grep => GREP_SHAPES,
            Engine::Rg => RG_SHAPES,
        }
    }

    /// This engine's `--no-filename`: grep's `-h`, rg's `-I`.
    fn no_filename(self) -> &'static Flag {
        match self {
            Engine::Grep => &GREP_NO_FILENAME,
            Engine::Rg => &RG_NO_FILENAME,
        }
    }

    /// This engine's `-N`/`--no-line-number`, which GNU grep does not have.
    fn no_line_number(self) -> Option<&'static Flag> {
        match self {
            Engine::Grep => None,
            Engine::Rg => Some(&NO_LINE_NUMBER),
        }
    }

    /// This engine's help flag: `-h`/`--help` for rg, `--help` alone for grep.
    fn help(self) -> &'static Flag {
        match self {
            Engine::Grep => &GREP_HELP,
            Engine::Rg => &RG_HELP,
        }
    }

    /// `-n -H --null` are parse aids (NUL keeps the regroup unambiguous, #1436);
    /// `-I` skips binary noise (-a overrides).
    fn parse_flags(self) -> &'static [&'static str] {
        match self {
            Engine::Grep => &["-n", "-H", "-I", "--null"],
            Engine::Rg => &["-n", "--with-filename", "--null"],
        }
    }
}

fn engine_command<T: AsRef<str>>(
    engine: Engine,
    extra_args: &[T],
    patterns: &[String],
    paths: &[String],
    line_buffered: bool,
) -> Command {
    let mut cmd = resolved_command(engine.bin());
    cmd.child_args(engine.parse_flags());
    for a in extra_args {
        cmd.child_arg(a.as_ref());
    }
    if line_buffered {
        // The engine writes through a pipe, so flush each match immediately.
        cmd.child_arg("--line-buffered");
    }
    for p in patterns {
        cmd.child_args(["-e", p]);
    }
    cmd.child_arg("--");
    cmd.child_args(paths);
    cmd
}

fn write_match_line(
    output: &mut String,
    file: &str,
    line_num: usize,
    is_match: bool,
    content: &str,
    show_file: bool,
    show_line: bool,
) {
    let sep = if is_match { ':' } else { '-' };
    if show_file {
        output.push_str(file);
        output.push(sep);
    }
    if show_line {
        let _ = write!(output, "{line_num}");
        output.push(sep);
    }
    output.push_str(content);
    output.push('\n');
}

fn format_match_line(line: &str, show_file: bool, show_line: bool) -> Option<String> {
    let (file, line_num, is_match, content) = parse_match_line(line)?;
    let mut output = String::new();
    write_match_line(
        &mut output,
        file,
        line_num,
        is_match,
        content,
        show_file,
        show_line,
    );
    Some(output)
}

fn write_stdout_ignoring_broken_pipe(s: &str) -> Result<()> {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    match out.write_all(s.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Emits each piped match as it arrives. Buffered search waits for EOF, so
/// `tail -f app.log | rtk grep ERROR` would otherwise show no matches.
struct SearchStreamFilter {
    show_file: bool,
    show_line: bool,
    max_results: usize,
    shown: usize,
    cap_reported: bool,
}

impl StreamFilter for SearchStreamFilter {
    fn feed_line(&mut self, line: &str) -> Option<String> {
        let Some(output) = format_match_line(line, self.show_file, self.show_line) else {
            if line == "--" && self.shown >= self.max_results {
                return None;
            }
            return Some(format!("{line}\n"));
        };

        if self.shown >= self.max_results {
            if self.cap_reported {
                return None;
            }
            self.cap_reported = true;
            return Some(format!(
                "[rtk] output capped at {} results\n",
                self.max_results
            ));
        }

        self.shown += 1;
        Some(output)
    }

    fn flush(&mut self) -> String {
        String::new()
    }
}

/// The default for "should the filename be shown", when the user asked for neither `-H` nor
/// `-h` (`DetectedFlags::show_file`): multiple paths, or a directory among them, or any
/// recursion, however many operands. BSD grep prefixes a lone file operand under `-r`, and GNU
/// grep 3.12 does not; RTK forces `-H` on the engine and cannot tell which grep it runs, so it
/// keeps the prefix, which is never wrong information.
fn wants_show_file(paths: &[String], recursive: bool) -> bool {
    recursive || paths.len() > 1 || paths.iter().any(|p| std::path::Path::new(p).is_dir())
}

#[allow(clippy::too_many_arguments)]
fn run_streaming_search(
    timer: &tracking::TimedExecution,
    engine: Engine,
    extra_args: &[String],
    patterns: &[String],
    paths: &[String],
    max_results: usize,
    real_cmd: &str,
    detected_flags: DetectedFlags,
) -> Result<i32> {
    let filter = SearchStreamFilter {
        show_file: detected_flags
            .show_file
            .unwrap_or_else(|| wants_show_file(paths, detected_flags.recursive)),
        show_line: detected_flags.show_line,
        max_results,
        shown: 0,
        cap_reported: false,
    };
    let mut cmd = engine_command(engine, extra_args, patterns, paths, true);
    let result = stream::run_streaming(
        &mut cmd,
        StdinMode::Inherit,
        FilterMode::Streaming(Box::new(filter)),
    )
    .context("search failed")?;

    timer.track(
        real_cmd,
        &format!("rtk {}", engine.label()),
        &result.raw_stdout,
        &result.filtered,
    );
    Ok(result.exit_code)
}

/// Runs the agent's command verbatim for forms RTK does not group: format/shape
/// flags and pattern-less modes (`--files`, `--type-list`).
///
/// One exception: a bare file list (`-l`/`-L`/`--files`, see [`is_bare_file_list`]) has its
/// shared directory prefix folded into a header when captured. The streaming form reads
/// stdin, where the only "file" is `(standard input)`, so it has nothing to fold.
fn passthrough<T: AsRef<str>>(
    timer: &tracking::TimedExecution,
    engine: Engine,
    args: &[T],
    real_cmd: &str,
    stream_stdin: bool,
    fold_file_list: bool,
) -> Result<i32> {
    let mut cmd = resolved_command(engine.bin());
    if stream_stdin
        && !std::io::stdout().is_terminal()
        && (engine != Engine::Grep || grep_supports_flags(&["--line-buffered"]))
    {
        // Keep passthrough output live when stdout is piped.
        cmd.child_arg("--line-buffered");
    }
    for a in args {
        cmd.child_arg(a.as_ref());
    }

    if stream_stdin || !fold_file_list {
        let exit_code =
            stream::run_streaming(&mut cmd, StdinMode::Inherit, FilterMode::Passthrough)
                .context("search failed")?
                .exit_code;
        timer.track_passthrough(real_cmd, &tracking::passthrough_label(real_cmd));
        return Ok(exit_code);
    }

    match exec_capture_or_stream_stdin(&mut cmd, RAW_CAP, SEARCH_STDERR_CAP)
        .context("search failed")?
    {
        CappedCapture::Captured {
            result,
            stderr_truncated,
        } => {
            let cleaned = strip_ansi(&result.stdout);
            let folded = fold_path_prefix(&cleaned).filter(|f| never_worse(&cleaned, f) == f);
            match &folded {
                Some(folded) => write_stdout_ignoring_broken_pipe(folded)?,
                None => write_stdout_ignoring_broken_pipe(&cleaned)?,
            }
            emit_stderr(&result.stderr, stderr_truncated);
            match &folded {
                // Real sizes, so the fold shows up in `rtk gain`.
                Some(folded) => timer.track(
                    real_cmd,
                    &format!("rtk {}", engine.label()),
                    &cleaned,
                    folded,
                ),
                // 0/0 keeps an unchanged passthrough from diluting the savings statistics.
                None => timer.track_passthrough(real_cmd, &tracking::passthrough_label(real_cmd)),
            }
            Ok(result.exit_code)
        }
        CappedCapture::Streamed {
            exit_code,
            stderr,
            stderr_truncated,
        } => {
            emit_stderr(&stderr, stderr_truncated);
            timer.track_passthrough(real_cmd, &tracking::passthrough_label(real_cmd));
            Ok(exit_code)
        }
    }
}

fn emit_stderr(stderr: &str, truncated: bool) {
    if !stderr.is_empty() {
        eprint!("{}", stderr);
    }
    if truncated {
        eprintln!("[rtk] warning: stderr exceeds 1 MiB — truncated");
    }
}

/// Folds the directory prefix every line of a file list shares into a one-line header, then
/// emits each path's remaining tail in engine order:
///
/// ```text
/// /home/u/proj/src/ (3 files)
/// a/foo.rs
/// a/bar.rs
/// b/baz.rs
/// ```
///
/// Agents search from absolute roots, so `-l` output restates the same long prefix on every
/// line; that prefix is the whole redundancy of the list. The transform is lossless (each path
/// is `prefix + tail`) and needs no cap or tee. `None` when there is nothing to fold: fewer
/// than two lines, a line that is not a plain path (empty, NUL-joined under `-Z`, carrying a
/// `\r` that `lines()` would drop, or an escape such as an rg `--hyperlink-format` OSC 8 link
/// that `strip_ansi` leaves in place), or no shared directory component. The prefix is cut on whole components, never inside one, so
/// `/a/foobar/x` and `/a/foobaz/y` share `/a/`, not `/a/fooba`.
///
/// KNOWN LIMITATION: only `/` separates components, so Windows-style `\` paths never fold.
fn fold_path_prefix(raw: &str) -> Option<String> {
    // Checked on the raw text: `lines()` would already have dropped a `\r` before `\n`.
    if raw.contains(['\0', '\r', '\x1b']) {
        return None;
    }
    let paths: Vec<&str> = raw.lines().collect();
    if paths.len() < 2 || paths.iter().any(|p| p.is_empty()) {
        return None;
    }

    fn dirs(path: &str) -> Vec<&str> {
        match path.rsplit_once('/') {
            Some((dir, _)) => dir.split('/').collect(),
            None => Vec::new(),
        }
    }

    let first = dirs(paths[0]);
    let mut common = first.len();
    for path in &paths[1..] {
        let shared = dirs(path)
            .iter()
            .zip(&first)
            .take(common)
            .take_while(|(a, b)| a == b)
            .count();
        common = shared;
        if common == 0 {
            return None;
        }
    }

    // An absolute path splits to a leading empty component, so `/a/b` rejoins with its slash;
    // a bare `/` root is the one prefix that saves nothing.
    let prefix = format!("{}/", first[..common].join("/"));
    if prefix.len() <= 1 {
        return None;
    }

    let mut out = format!("{} ({} files)\n", prefix, paths.len());
    for path in &paths {
        out.push_str(path.strip_prefix(&prefix).unwrap_or(path));
        out.push('\n');
    }
    Some(out)
}

pub fn run(
    engine: Engine,
    max_line_len: usize,
    max_results: usize,
    context_only: bool,
    args: &[String],
    verbose: u8,
) -> Result<i32> {
    let timer = tracking::TimedExecution::start();
    // Restored first: every check below classifies these args, and clap ate the boundary.
    let args = &args_utils::restore_double_dash(args);

    let tokens = tokenize_search_args(args, engine);
    let asks_for_help = asks_for_help(engine, &tokens);
    let dangling_value_flag = tokens
        .iter()
        .any(|t| t.value_spec().is_some() && t.value(&tokens).is_none());
    if dangling_value_flag {
        let real_cmd = with_args(engine.bin(), &display_args(args));
        return passthrough(&timer, engine, args, &real_cmd, false, false);
    }

    if asks_for_help {
        let mut cmd = resolved_command(engine.bin());
        cmd.child_args(args);
        let result = exec_capture_unguarded(&mut cmd).context("search failed")?;
        print!("{}", result.stdout);
        if !result.stderr.is_empty() {
            eprint!("{}", result.stderr);
        }
        return Ok(result.exit_code);
    }

    let real_cmd = with_args(engine.label(), &display_args(args));
    let rtk_label = format!("rtk {}", engine.label());

    let (patterns, paths, extra_args, extra_args_has_format_flag, detected_flags) =
        extract_pattern_path(&tokens, engine);

    if patterns.is_empty() {
        // `rg --files` lists paths without a pattern; fold it like `-l`.
        let fold = tokens_are_bare_file_list(engine, &tokens);
        return passthrough(&timer, engine, args, &real_cmd, false, fold);
    }

    let pattern_display = if patterns.len() == 1 {
        patterns[0].clone()
    } else {
        patterns.join("|")
    };

    let path_display = paths.join(" ");

    if verbose > 0 {
        eprintln!("grep: '{}' in {}", pattern_display, path_display);
    }

    let reads_piped_stdin =
        stdin_is_readable() && (paths.is_empty() || paths.iter().any(|path| path == "-"));

    // format/shape flags (-c/-l/-o/...): already-minimal native output, passthrough.
    if extra_args_has_format_flag {
        let fold = tokens_are_bare_file_list(engine, &tokens);
        return passthrough(&timer, engine, args, &real_cmd, reads_piped_stdin, fold);
    }

    if reads_piped_stdin {
        if engine == Engine::Grep
            && !grep_supports_flags(&[engine.parse_flags(), &["--line-buffered"]].concat())
        {
            return passthrough(&timer, engine, args, &real_cmd, true, false);
        }
        return run_streaming_search(
            &timer,
            engine,
            &extra_args,
            &patterns,
            &paths,
            max_results,
            &real_cmd,
            detected_flags,
        );
    }

    let context_re = if context_only {
        Regex::new(&format!(
            "(?i).{{0,20}}{}.*",
            regex::escape(&pattern_display)
        ))
        .ok()
    } else {
        None
    };

    let per_file = config::limits().grep_max_per_file;
    let mut collector = SearchCollector::new(
        max_line_len,
        max_results,
        per_file,
        detected_flags.context,
        context_re,
        pattern_display,
        CollectorCaps::default(),
    );

    let mut cmd = engine_command(engine, &extra_args, &patterns, &paths, false);
    let stream_res = exec_stream_lines_stdin(
        &mut cmd,
        SEARCH_STDERR_CAP,
        MAX_SEARCH_LINE_BYTES,
        |line, line_truncated| collector.feed_line(line, line_truncated),
    )
    .context("search failed")?;

    let exit_code = stream_res.exit_code;

    // Unparseable shape re-runs verbatim below (with its own stderr), so handle it
    // before surfacing this run's stderr (#2333).
    if stream_res.broken_early || collector.unparsed {
        return passthrough(&timer, engine, args, &real_cmd, false, false);
    }

    // BusyBox/non-GNU grep rejects RTK's injected parse aids (BusyBox: `--null`) with
    // exit 2 and no stdout; fall back to the agent's original command verbatim (#5192).
    if engine == Engine::Grep
        && exit_code == 2
        && !collector.has_non_whitespace
        && is_unsupported_parse_flag_stderr(&stream_res.stderr)
    {
        return passthrough(&timer, engine, args, &real_cmd, false, false);
    }

    emit_stderr(&stream_res.stderr, stream_res.stderr_truncated);

    if !collector.has_non_whitespace {
        timer.track_bytes(&real_cmd, &rtk_label, stream_res.stdout_bytes, "");
        return Ok(exit_code);
    }

    // Mirror what the real command prints: the filename only when grep/rg would
    // show one (multiple files, a directory, any recursion, or -H), the
    // line number only with -n. We force -nH --null for robust parsing, then drop what the
    // engine itself would not have shown.
    // With no path given, rg walks the cwd, and there the filename is the only way to tell
    // matches apart -- real rg prints it even when a single file matched. grep with no path
    // reads stdin instead (whatever stdin is), where a filename would be `(standard input)`,
    // so the same reasoning does not carry over.
    let walks_cwd = engine == Engine::Rg && paths.is_empty();
    let show_file = detected_flags.show_file.unwrap_or_else(|| {
        collector.total_files() > 1
            || walks_cwd
            || wants_show_file(&paths, detected_flags.recursive)
    });
    let show_line = detected_flags.show_line;

    let output = collector.finish(show_file, show_line);

    write_stdout_ignoring_broken_pipe(&output)?;
    timer.track_bytes(&real_cmd, &rtk_label, stream_res.stdout_bytes, &output);

    Ok(exit_code)
}

#[derive(Clone, Copy)]
struct CollectorCaps {
    raw_cap: usize,
    per_file_tee_cap: usize,
    total_per_file_tee_cap: usize,
    skipped_tee_cap: usize,
}

impl Default for CollectorCaps {
    fn default() -> Self {
        Self {
            raw_cap: RAW_CAP,
            per_file_tee_cap: PER_FILE_TEE_CAP,
            total_per_file_tee_cap: TOTAL_PER_FILE_TEE_CAP,
            skipped_tee_cap: SKIPPED_TEE_CAP,
        }
    }
}

#[derive(Default)]
struct FileBucket {
    shown_entries: Vec<(usize, bool, String)>,
    shown_entry_bytes: usize,
    total_entries: usize,
    total_matches: usize,
    overflow_tee: String,
    overflow_tee_truncated: bool,
}

/// Single-pass bounded aggregator for `rtk grep` / `rtk rg` output.
///
/// Keeps exact match/file/byte totals across the full engine stream while bounding
/// retained display entries (`by_file`), per-file overflow tee text, skipped-file
/// tee text, and the raw fallback buffer (`plain_raw`).
struct SearchCollector {
    max_line_len: usize,
    max_results: usize,
    per_file: usize,
    has_context: bool,
    context_re: Option<Regex>,
    pattern_display: String,
    caps: CollectorCaps,

    by_file: BTreeMap<String, FileBucket>,
    stored_entry_bytes: usize,
    total_per_file_tee_bytes: usize,
    entries_capped: bool,

    extra_files: usize,
    last_untracked_file: String,
    skipped_tee: String,
    skipped_tee_truncated: bool,

    plain_raw: Option<String>,
    plain_content_bytes: usize,
    rtk_output_upper_bound: usize,
    any_file_match_overflow: bool,
    capture_capped: bool,

    total_matches: usize,
    has_non_whitespace: bool,
    unparsed: bool,
}

impl SearchCollector {
    fn new(
        max_line_len: usize,
        max_results: usize,
        per_file: usize,
        has_context: bool,
        context_re: Option<Regex>,
        pattern_display: String,
        caps: CollectorCaps,
    ) -> Self {
        // Conservative upper bound on `rtk_output.len()` when capped: each displayed
        // slot carries at most `max_line_len` UTF-8 chars + compacted path + trailer.
        let rtk_output_upper_bound = max_results
            .saturating_mul(max_line_len.saturating_mul(4).saturating_add(512))
            .saturating_add(4096);
        Self {
            max_line_len,
            max_results,
            per_file,
            has_context,
            context_re,
            pattern_display,
            caps,
            by_file: BTreeMap::new(),
            stored_entry_bytes: 0,
            total_per_file_tee_bytes: 0,
            entries_capped: false,
            extra_files: 0,
            last_untracked_file: String::new(),
            skipped_tee: String::new(),
            skipped_tee_truncated: false,
            plain_raw: Some(String::new()),
            plain_content_bytes: 0,
            rtk_output_upper_bound,
            any_file_match_overflow: false,
            capture_capped: false,
            total_matches: 0,
            has_non_whitespace: false,
            unparsed: false,
        }
    }

    fn total_files(&self) -> usize {
        self.by_file.len() + self.extra_files
    }

    fn is_known_capped(&self) -> bool {
        self.total_matches > self.max_results
            || self.total_files() > self.max_results
            || self.any_file_match_overflow
            || self.entries_capped
    }

    fn drop_plain_raw(&mut self) {
        self.plain_raw = None;
    }

    fn push_plain_raw(&mut self, line: &str, min_rendered_bytes: usize) {
        if self.plain_raw.is_none() {
            return;
        }
        self.plain_content_bytes = self.plain_content_bytes.saturating_add(min_rendered_bytes);
        let known_capped = self.is_known_capped();
        if known_capped && self.plain_content_bytes > self.rtk_output_upper_bound {
            self.drop_plain_raw();
            return;
        }
        let next_len = self
            .plain_raw
            .as_ref()
            .map_or(0, String::len)
            .saturating_add(line.len())
            .saturating_add(1);
        if next_len > self.caps.raw_cap {
            if !known_capped {
                self.capture_capped = true;
            }
            self.drop_plain_raw();
            return;
        }
        if let Some(buf) = self.plain_raw.as_mut() {
            buf.push_str(line);
            buf.push('\n');
        }
    }

    fn feed_line(&mut self, line: &str, line_truncated: bool) -> ControlFlow<()> {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            self.has_non_whitespace = true;
        }

        let Some((file, line_num, is_match, content)) = parse_match_line(line) else {
            if is_unparsed_line(line) {
                self.unparsed = true;
                return ControlFlow::Break(());
            }
            if line == "--" {
                self.push_plain_raw("--", 3);
            }
            return ControlFlow::Continue(());
        };

        if line_truncated {
            self.capture_capped = true;
            self.drop_plain_raw();
        }

        if is_match {
            self.total_matches += 1;
        }

        self.route_match(file, line_num, is_match, content);
        if !line_truncated {
            self.push_plain_raw(line, content.len().saturating_add(1));
        }

        ControlFlow::Continue(())
    }

    fn route_match(&mut self, file: &str, line_num: usize, is_match: bool, content: &str) {
        if self.by_file.contains_key(file) {
            self.record_in_existing_bucket(file, line_num, is_match, content);
            return;
        }

        if self.max_results == 0 {
            self.record_untracked(file, line_num, is_match, content);
            return;
        }

        if self.by_file.len() < self.max_results {
            self.by_file.insert(file.to_string(), FileBucket::default());
            self.record_in_existing_bucket(file, line_num, is_match, content);
            return;
        }

        let should_evict_last = self
            .by_file
            .last_key_value()
            .is_some_and(|(last, _)| file < last.as_str());
        if should_evict_last {
            if let Some((evicted_file, evicted_bucket)) = self.by_file.pop_last() {
                self.reclaim_and_archive_evicted(&evicted_file, evicted_bucket);
            }
            self.by_file.insert(file.to_string(), FileBucket::default());
            self.record_in_existing_bucket(file, line_num, is_match, content);
        } else {
            self.record_untracked(file, line_num, is_match, content);
        }
    }

    fn record_in_existing_bucket(
        &mut self,
        file: &str,
        line_num: usize,
        is_match: bool,
        content: &str,
    ) {
        let Some(bucket) = self.by_file.get_mut(file) else {
            return;
        };
        bucket.total_entries += 1;
        if is_match {
            bucket.total_matches += 1;
            if !self.has_context && bucket.total_matches > self.per_file {
                self.any_file_match_overflow = true;
            }
        }

        let per_file_limit = self.per_file.min(self.max_results);
        if bucket.shown_entries.len() < per_file_limit {
            if self.stored_entry_bytes < self.caps.raw_cap {
                let cleaned = clean_line(
                    content,
                    self.max_line_len,
                    self.context_re.as_ref(),
                    &self.pattern_display,
                );
                let cost = cleaned.len().saturating_add(32);
                bucket.shown_entry_bytes = bucket.shown_entry_bytes.saturating_add(cost);
                self.stored_entry_bytes = self.stored_entry_bytes.saturating_add(cost);
                bucket.shown_entries.push((line_num, is_match, cleaned));
                return;
            }
            self.entries_capped = true;
        }

        if bucket.overflow_tee_truncated
            || self.total_per_file_tee_bytes >= self.caps.total_per_file_tee_cap
            || bucket.overflow_tee.len() >= self.caps.per_file_tee_cap
        {
            bucket.overflow_tee_truncated = true;
            return;
        }

        let cleaned = clean_line(
            content,
            self.max_line_len,
            self.context_re.as_ref(),
            &self.pattern_display,
        );
        let prev_len = bucket.overflow_tee.len();
        push_match_block_line(&mut bucket.overflow_tee, file, line_num, is_match, &cleaned);
        let added = bucket.overflow_tee.len().saturating_sub(prev_len);
        if bucket.overflow_tee.len() > self.caps.per_file_tee_cap
            || self.total_per_file_tee_bytes.saturating_add(added)
                > self.caps.total_per_file_tee_cap
        {
            bucket.overflow_tee.truncate(prev_len);
            bucket.overflow_tee_truncated = true;
        } else {
            self.total_per_file_tee_bytes = self.total_per_file_tee_bytes.saturating_add(added);
        }
    }

    fn reclaim_and_archive_evicted(&mut self, file: &str, bucket: FileBucket) {
        self.stored_entry_bytes = self
            .stored_entry_bytes
            .saturating_sub(bucket.shown_entry_bytes);
        self.total_per_file_tee_bytes = self
            .total_per_file_tee_bytes
            .saturating_sub(bucket.overflow_tee.len());
        self.extra_files += 1;
        append_bucket_to_skipped(
            &mut self.skipped_tee,
            &mut self.skipped_tee_truncated,
            self.caps.skipped_tee_cap,
            file,
            &bucket,
        );
    }

    fn record_untracked(&mut self, file: &str, line_num: usize, is_match: bool, content: &str) {
        if self.last_untracked_file != file {
            self.extra_files += 1;
            self.last_untracked_file.clear();
            self.last_untracked_file.push_str(file);
        }
        if self.skipped_tee_truncated || self.skipped_tee.len() >= self.caps.skipped_tee_cap {
            self.skipped_tee_truncated = true;
            return;
        }
        let cleaned = clean_line(
            content,
            self.max_line_len,
            self.context_re.as_ref(),
            &self.pattern_display,
        );
        let prev_len = self.skipped_tee.len();
        push_match_block_line(&mut self.skipped_tee, file, line_num, is_match, &cleaned);
        if self.skipped_tee.len() > self.caps.skipped_tee_cap {
            self.skipped_tee.truncate(prev_len);
            self.skipped_tee_truncated = true;
        }
    }

    fn finish(self, show_file: bool, show_line: bool) -> String {
        let total_files = self.total_files();
        let mut body = String::new();
        let mut shown = 0usize;
        let mut skipped_files = 0usize;
        let mut final_skipped_tee = String::new();
        let mut final_skipped_truncated = false;

        for (idx, (file, bucket)) in self.by_file.into_iter().enumerate() {
            if shown >= self.max_results {
                skipped_files += 1;
                append_bucket_to_skipped(
                    &mut final_skipped_tee,
                    &mut final_skipped_truncated,
                    self.caps.skipped_tee_cap,
                    &file,
                    &bucket,
                );
                continue;
            }

            let file_display = compact_path(&file);
            let mut file_shown = 0usize;
            let mut prev_line: usize = 0;
            for (line_num, is_match, content) in bucket.shown_entries.iter().take(self.per_file) {
                if shown >= self.max_results {
                    break;
                }
                if self.has_context && prev_line > 0 && *line_num > prev_line + 1 {
                    body.push_str("--\n");
                }
                prev_line = *line_num;
                write_match_line(
                    &mut body,
                    &file_display,
                    *line_num,
                    *is_match,
                    content,
                    show_file,
                    show_line,
                );
                shown += 1;
                file_shown += 1;
            }

            let remaining = bucket.total_entries.saturating_sub(file_shown);
            if remaining == 0 {
                continue;
            }
            let has_buffered_hidden =
                bucket.shown_entries.len() > file_shown || !bucket.overflow_tee.is_empty();
            if !has_buffered_hidden {
                let _ = writeln!(body, "  +{} more in {}", remaining, file_display);
                continue;
            }
            // Tee the file's buffered matches (real path) so the tail hint recovers them
            // openably, skipping the lines already shown.
            let mut full_block = match_block(&file, &bucket.shown_entries);
            full_block.push_str(&bucket.overflow_tee);
            if bucket.overflow_tee_truncated {
                full_block.push_str(TEE_TRUNCATED_FOOTER);
            }
            match crate::core::tee::force_tee_tail_hint(
                &full_block,
                &grep_slug(idx, &file),
                file_shown + 1,
            ) {
                Some(hint) => {
                    let _ = writeln!(body, "  +{} more in {} {}", remaining, file_display, hint);
                }
                None => {
                    let _ = writeln!(body, "  +{} more in {}", remaining, file_display);
                }
            }
        }

        skipped_files += self.extra_files;
        if skipped_files > 0 {
            append_capped_text(
                &mut final_skipped_tee,
                &mut final_skipped_truncated,
                self.caps.skipped_tee_cap,
                &self.skipped_tee,
            );
            if self.skipped_tee_truncated {
                final_skipped_truncated = true;
            }
            if final_skipped_truncated && !final_skipped_tee.is_empty() {
                final_skipped_tee.push_str(TEE_TRUNCATED_FOOTER);
            }
            let hint = crate::core::tee::force_tee_tail_hint(&final_skipped_tee, "grep_skipped", 1)
                .map(|h| format!(" {}", h))
                .unwrap_or_default();
            let _ = writeln!(body, "+{} more files{}", skipped_files, hint);
        }

        // Switch to the grouped form only when capping actually shrank the output;
        // otherwise emit the faithful baseline, so RTK never exceeds the real command.
        let capped = shown < self.total_matches
            || skipped_files > 0
            || self.entries_capped
            || self.capture_capped;
        let rtk_output = if capped {
            format!(
                "{} matches in {} files:\n\n{}",
                self.total_matches, total_files, body
            )
        } else {
            body
        };

        if let Some(plain_raw) = self.plain_raw {
            let plain = render_plain(&plain_raw, show_file, show_line);
            if capped && rtk_output.len() < plain.len() {
                rtk_output
            } else {
                plain
            }
        } else {
            rtk_output
        }
    }
}

fn append_capped_text(dest: &mut String, truncated: &mut bool, cap: usize, text: &str) {
    if text.is_empty() {
        return;
    }
    if *truncated || dest.len() >= cap {
        *truncated = true;
        return;
    }
    let room = cap - dest.len();
    if text.len() <= room {
        dest.push_str(text);
    } else {
        let cut = text.as_bytes()[..room]
            .iter()
            .rposition(|&b| b == b'\n')
            .map(|i| i + 1)
            .unwrap_or(0);
        if cut > 0 {
            dest.push_str(&text[..cut]);
        }
        *truncated = true;
    }
}

fn append_bucket_to_skipped(
    dest: &mut String,
    truncated: &mut bool,
    cap: usize,
    file: &str,
    bucket: &FileBucket,
) {
    if *truncated || dest.len() >= cap {
        *truncated = true;
        return;
    }
    for (line_num, is_match, content) in &bucket.shown_entries {
        let prev_len = dest.len();
        push_match_block_line(dest, file, *line_num, *is_match, content);
        if dest.len() > cap {
            dest.truncate(prev_len);
            *truncated = true;
            return;
        }
    }
    append_capped_text(dest, truncated, cap, &bucket.overflow_tee);
    if bucket.overflow_tee_truncated {
        *truncated = true;
    }
}

fn render_plain(plain_raw: &str, show_file: bool, show_line: bool) -> String {
    let mut plain = String::with_capacity(plain_raw.len());
    for line in plain_raw.lines() {
        if let Some((file, line_num, is_match, content)) = parse_match_line(line) {
            write_match_line(
                &mut plain, file, line_num, is_match, content, show_file, show_line,
            );
        } else if line == "--" {
            plain.push_str("--\n");
        }
    }
    plain
}

/// Parses a single rg/grep match or context line of the form `file\0line_number[:-]content`.
/// Requires `-0`/`--null` so the filename is NUL-separated -- NUL can't appear in file paths,
/// so this stays unambiguous even with `:` in the content or path. The `bool` is `true` for a
/// match line (`:` separator), `false` for context (`-`, from `-A`/`-B`/`-C`).
fn parse_match_line(line: &str) -> Option<(&str, usize, bool, &str)> {
    let (file, rest) = line.split_once('\0')?;
    if file.is_empty() {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut digit_end = 0;
    while digit_end < bytes.len() && bytes[digit_end].is_ascii_digit() {
        digit_end += 1;
    }
    if digit_end == 0 {
        return None;
    }
    let is_match = match *bytes.get(digit_end)? {
        b':' => true,
        b'-' => false,
        _ => return None,
    };
    let line_num: usize = rest[..digit_end].parse().ok()?;
    let content = &rest[digit_end + 1..];
    Some((file, line_num, is_match, content))
}

/// True for `--version` and the engine's help flag before the boundary: those pass through to
/// the engine unfiltered. Past `--` they are the pattern, since `rtk grep -- --version`
/// searches *for* that string. `-h` is rg's `--help` and grep's `--no-filename`. `tokens` are
/// read with `engine`'s grammar ([`tokenize_search_args`]).
fn asks_for_help(engine: Engine, tokens: &[Token<'_>]) -> bool {
    arg_tokenizer::before_dashdash(tokens)
        .iter()
        .any(|t| t.is_one_of(&[*engine.help(), VERSION]))
}

/// Minimal/shape forms the agent already chose (`-c`/`-l`/`--json`/...): a file list or
/// another shape flag, each as its own engine declares it ([`GREP_SHAPES`], [`RG_SHAPES`]).
/// The same letter can mean something unrelated to output shape on the other engine: `-L` is
/// grep's `--files-without-match` but rg's `--follow`, `-z` is grep's `--null-data` but rg's
/// `--search-zip`, and `-T` is grep's `--initial-tab` but rg's value-taking `--type-not`.
/// `token` is read with `engine`'s grammar ([`tokenize_search_args`]).
fn is_format_flag_token(engine: Engine, token: &Token<'_>) -> bool {
    token.is_one_of(engine.file_lists()) || token.is_one_of(engine.shapes())
}

/// True when the command's only shape flag is a file list -- `-l`/`--files-with-matches`,
/// `--files-without-match` (with grep's `-L`), or rg's `--files` -- so every stdout line is one
/// plain path and [`fold_path_prefix`] applies. Any other shape flag changes the line
/// (`-c` appends `:count`, `-Z`/`--null` joins with NUL, `--json` wraps it) or removes it
/// (`-q`), so the list is left verbatim.
pub(crate) fn is_bare_file_list<T: AsRef<str>>(engine: Engine, args: &[T]) -> bool {
    tokens_are_bare_file_list(engine, &tokenize_search_args(args, engine))
}

/// [`is_bare_file_list`] for args already read with the engine's grammar.
fn tokens_are_bare_file_list(engine: Engine, tokens: &[Token<'_>]) -> bool {
    let mut file_list = false;
    for t in tokens {
        if t.is_one_of(engine.file_lists()) {
            file_list = true;
        } else if t.is_one_of(engine.shapes()) {
            return false;
        }
    }
    file_list
}

/// True for `-H`/`--with-filename`, an explicit request for the filename prefix (same meaning
/// for both engines).
fn is_show_file_token(token: &Token<'_>) -> bool {
    token.is(&WITH_FILENAME)
}

/// Whether `token` sets grep's directory action, and if so whether that action is recursion:
/// `-r`/`--recursive` and `-R`/`--dereference-recursive` recurse, and `-d`/`--directories`
/// recurses for `recurse` and not for `read` or `skip`. grep keeps the last one: `-r -d read`
/// reads a directory operand as a file, and `-d read -r` walks it. grep also takes any prefix
/// that names one action alone, so `rec` is `recurse` and `re` is an error.
///
/// Recursion is not a filename request: it only makes the prefix the default, and an explicit
/// `-h` still wins whichever side of it the recursion flag is typed on (see [`wants_show_file`]
/// for when it counts). ripgrep has none of these spellings (`-r` is `--replace` and `-d` is
/// `--max-depth`, see [`RG_GRAMMAR`]), so an rg token never sets it. `token` is read with
/// `engine`'s grammar ([`tokenize_search_args`]).
fn recursion_set_by(engine: Engine, token: &Token<'_>, tokens: &[Token<'_>]) -> Option<bool> {
    if engine == Engine::Rg {
        return None;
    }
    match token.flag() {
        Some(&DEREFERENCE_RECURSIVE | &RECURSIVE) => Some(true),
        Some(&DIRECTORIES) => {
            let action = token.value(tokens).unwrap_or_default();
            Some(action.len() >= "rec".len() && "recurse".starts_with(action))
        }
        _ => None,
    }
}

/// True for `-n`/`--line-number` (identical meaning for both engines).
fn is_show_line_on_token(token: &Token<'_>) -> bool {
    token.is(&LINE_NUMBER)
}

/// True for `--no-filename` and its short spelling, grep's `-h` and rg's `-I` (negates
/// [`is_show_file_token`]). RTK forces `-H` so it can parse the output, so the user's request
/// has to be honoured at display time instead -- leaving it in the engine command would defeat
/// RTK's own parse and force a second run. `token` is read with `engine`'s grammar
/// ([`tokenize_search_args`]).
fn is_show_file_off_token(engine: Engine, token: &Token<'_>) -> bool {
    token.is(engine.no_filename())
}

/// True for `-N`/`--no-line-number` (negates [`is_show_line_on_token`]). ripgrep-only: GNU grep
/// has neither spelling and exits 2 on both, so its grammar does not declare them and
/// recognising them there would swallow a flag the engine itself refuses. `token` is read with
/// `engine`'s grammar ([`tokenize_search_args`]).
fn is_show_line_off_token(engine: Engine, token: &Token<'_>) -> bool {
    engine.no_line_number().is_some_and(|flag| token.is(flag))
}

/// True for a context-window flag: `-A`/`-B`/`-C`, their long forms, or -- grep only -- the
/// `-NUM` shorthand for `--context=NUM` (the tokenizer keeps that digit run as one `Short`
/// token). ripgrep has no `-NUM`; its `-0` is `--null`, so reading a digit as context there
/// changes the output shape for a flag that has nothing to do with context.
fn is_context_token(engine: Engine, token: &Token<'_>) -> bool {
    matches!(
        token.flag(),
        Some(&AFTER_CONTEXT | &BEFORE_CONTEXT | &CONTEXT)
    ) || (token.kind == TokenKind::Short
        && engine == Engine::Grep
        && arg_tokenizer::is_digit_run(token.text))
}

/// Flags detected during [`extract_pattern_path`]'s own token pass, replacing the
/// reconstructed-string scans `show_file`/`show_line`/`has_context_flag` used to rely on (see
/// the ambiguity this avoids: a value-taking flag's own value,
/// pushed into `flags` as a bare string, could otherwise be misread as one of these).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DetectedFlags {
    /// What the user asked for with `-H`/`--with-filename` (`Some(true)`) or
    /// `-h`/`--no-filename` (`Some(false)`), last spelling winning as both engines do; `None`
    /// when they said neither, leaving the decision to `recursive` and to the paths (multiple
    /// paths, a directory among them), which the call sites check against `paths` themselves.
    show_file: Option<bool>,
    /// `-n`/`--line-number`, unless negated by `-N`/`--no-line-number`.
    show_line: bool,
    /// grep's `-r`/`-R` in either spelling: not a filename request, only a reason to show one by
    /// default, so it feeds `show_file`'s fallback ([`wants_show_file`]) rather than overriding it.
    recursive: bool,
    /// `-A`/`-B`/`-C` or their long forms.
    context: bool,
}

/// Test-only convenience wrapper; the production call site gets this from the
/// `has_format_flag` extract_pattern_path already returns, computed in the same token pass
/// instead of tokenizing the reconstructed `flags` strings a second time.
#[cfg(test)]
fn has_format_flag<T: AsRef<str>>(engine: Engine, extra_args: &[T]) -> bool {
    // The module's shared tokenizer, so a value-taking flag's value (e.g. `-e --json`, where
    // "--json" is -e's pattern, not the real --json flag) is classified exactly as
    // extract_pattern_path classifies it.
    let tokens = tokenize_search_args(extra_args, engine);
    tokens.iter().any(|t| is_format_flag_token(engine, t))
}

fn clean_line(line: &str, max_len: usize, context_re: Option<&Regex>, pattern: &str) -> String {
    let trimmed = line.trim();

    if let Some(re) = context_re
        && let Some(m) = re.find(trimmed)
    {
        let matched = m.as_str();
        if matched.len() <= max_len {
            return matched.to_string();
        }
    }

    if trimmed.len() <= max_len {
        trimmed.to_string()
    } else {
        let lower = trimmed.to_lowercase();
        let pattern_lower = pattern.to_lowercase();

        if let Some(pos) = lower.find(&pattern_lower) {
            let char_pos = lower[..pos].chars().count();
            let chars: Vec<char> = trimmed.chars().collect();
            let char_len = chars.len();

            let start = char_pos.saturating_sub(max_len / 3);
            let end = (start + max_len).min(char_len);
            let start = if end == char_len {
                end.saturating_sub(max_len)
            } else {
                start
            };

            let slice: String = chars[start..end].iter().collect();
            if start > 0 && end < char_len {
                format!("...{}...", slice)
            } else if start > 0 {
                format!("...{}", slice)
            } else {
                format!("{}...", slice)
            }
        } else {
            let t: String = trimmed.chars().take(max_len - 3).collect();
            format!("{}...", t)
        }
    }
}

fn compact_path(path: &str) -> String {
    if path.len() <= 50 {
        return path.to_string();
    }

    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() <= 3 {
        return path.to_string();
    }

    format!(
        "{}/.../{}/{}",
        parts[0],
        parts[parts.len() - 2],
        parts[parts.len() - 1]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::arg_tokenizer::assert_takes_value_table;

    /// [`super::extract_pattern_path`] on `args`, tokenized as [`run`] tokenizes them.
    fn extract_pattern_path<T: AsRef<str>>(
        args: &[T],
        engine: Engine,
    ) -> (Vec<String>, Vec<String>, Vec<String>, bool, DetectedFlags) {
        super::extract_pattern_path(&tokenize_search_args(args, engine), engine)
    }

    #[test]
    fn test_clean_line() {
        let line = "            const result = someFunction();";
        let cleaned = clean_line(line, 50, None, "result");
        assert!(!cleaned.starts_with(' '));
        assert!(cleaned.len() <= 50);
    }

    #[test]
    fn test_compact_path() {
        let path = "/Users/patrick/dev/project/src/components/Button.tsx";
        let compact = compact_path(path);
        assert!(compact.len() <= 60);
    }

    #[test]
    fn streaming_search_preserves_native_shape() {
        let mut filter = SearchStreamFilter {
            show_file: false,
            show_line: true,
            max_results: 10,
            shown: 0,
            cap_reported: false,
        };

        assert_eq!(
            filter.feed_line("engine warning"),
            Some("engine warning\n".to_string())
        );
        assert_eq!(
            filter.feed_line(concat!("(standard input)\0", "1:match")),
            Some("1:match\n".to_string())
        );
    }

    #[test]
    fn streaming_search_reports_the_cap_once() {
        let mut filter = SearchStreamFilter {
            show_file: false,
            show_line: true,
            max_results: 1,
            shown: 0,
            cap_reported: false,
        };

        assert_eq!(
            filter.feed_line(concat!("(standard input)\0", "1:first")),
            Some("1:first\n".to_string())
        );
        assert_eq!(
            filter.feed_line(concat!("(standard input)\0", "2:second")),
            Some("[rtk] output capped at 1 results\n".to_string())
        );
        assert_eq!(
            filter.feed_line(concat!("(standard input)\0", "3:third")),
            None
        );
        assert_eq!(filter.feed_line("--"), None);
    }

    #[test]
    fn test_clean_line_multibyte() {
        // Thai text that exceeds max_len in bytes
        let line = "  สวัสดีครับ นี่คือข้อความที่ยาวมากสำหรับทดสอบ  ";
        let cleaned = clean_line(line, 20, None, "ครับ");
        // Should not panic
        assert!(!cleaned.is_empty());
    }

    #[test]
    fn test_clean_line_emoji() {
        let line = "🎉🎊🎈🎁🎂🎄 some text 🎃🎆🎇✨";
        let cleaned = clean_line(line, 15, None, "text");
        assert!(!cleaned.is_empty());
    }

    // --- fold_path_prefix / is_bare_file_list ---

    #[test]
    fn fold_path_prefix_folds_shared_dir_into_header() {
        let raw =
            "/home/u/proj/src/a/foo.rs\n/home/u/proj/src/a/bar.rs\n/home/u/proj/src/b/baz.rs\n";
        assert_eq!(
            fold_path_prefix(raw).as_deref(),
            Some("/home/u/proj/src/ (3 files)\na/foo.rs\na/bar.rs\nb/baz.rs\n")
        );
    }

    #[test]
    fn fold_path_prefix_keeps_engine_order_and_relative_paths() {
        let raw = "src/z.rs\nsrc/a.rs\n";
        assert_eq!(
            fold_path_prefix(raw).as_deref(),
            Some("src/ (2 files)\nz.rs\na.rs\n")
        );
    }

    #[test]
    fn fold_path_prefix_cuts_on_whole_components() {
        // `/a/foobar` and `/a/foobaz` share `/a/`, never the byte run `/a/fooba`.
        let raw = "/a/foobar/x\n/a/foobaz/y\n";
        assert_eq!(
            fold_path_prefix(raw).as_deref(),
            Some("/a/ (2 files)\nfoobar/x\nfoobaz/y\n")
        );
    }

    #[test]
    fn fold_path_prefix_never_folds_into_a_filename() {
        // The shared prefix is a directory only; a file that sits at the prefix root keeps its
        // full name.
        let raw = "/a/b/c.rs\n/a/b/d/e.rs\n";
        assert_eq!(
            fold_path_prefix(raw).as_deref(),
            Some("/a/b/ (2 files)\nc.rs\nd/e.rs\n")
        );
    }

    #[test]
    fn fold_path_prefix_none_when_nothing_to_fold() {
        assert_eq!(fold_path_prefix(""), None, "empty");
        assert_eq!(fold_path_prefix("/a/b/c.rs\n"), None, "single line");
        assert_eq!(fold_path_prefix("a.rs\nb.rs\n"), None, "bare filenames");
        assert_eq!(
            fold_path_prefix("/x/a.rs\n/y/b.rs\n"),
            None,
            "only `/` shared"
        );
        assert_eq!(
            fold_path_prefix("src/a.rs\nlib/b.rs\n"),
            None,
            "no shared dir"
        );
        assert_eq!(fold_path_prefix("/a/b.rs\n\n/a/c.rs\n"), None, "blank line");
        assert_eq!(
            fold_path_prefix("/a/b.rs\0/a/c.rs\0"),
            None,
            "NUL-joined (-Z)"
        );
        assert_eq!(fold_path_prefix("/a/x\r\n/a/y\n"), None, "CR in a name");
        assert_eq!(
            fold_path_prefix("\x1b]8;;file:///a/x\x1b\\/a/x\n\x1b]8;;file:///a/y\x1b\\/a/y\n"),
            None,
            "OSC 8 hyperlink"
        );
    }

    #[test]
    fn fold_path_prefix_is_lossless() {
        let raw = "/p/q/a.rs\n/p/q/r/b.rs\n/p/q/c.rs\n";
        let folded = fold_path_prefix(raw).expect("folds");
        let mut lines = folded.lines();
        let header = lines.next().unwrap();
        let prefix = header.strip_suffix(" (3 files)").unwrap();
        let rebuilt: String = lines.map(|tail| format!("{prefix}{tail}\n")).collect();
        assert_eq!(rebuilt, raw);
    }

    #[test]
    fn bare_file_list_detects_list_flags_per_engine() {
        assert!(is_bare_file_list(Engine::Grep, &["-rl", "foo", "."]));
        assert!(is_bare_file_list(Engine::Grep, &["-L", "foo", "."]));
        assert!(is_bare_file_list(
            Engine::Grep,
            &["--files-with-matches", "foo"]
        ));
        assert!(is_bare_file_list(Engine::Rg, &["-l", "foo"]));
        assert!(is_bare_file_list(Engine::Rg, &["--files", "src"]));
        // rg's -L is --follow, not a list.
        assert!(!is_bare_file_list(Engine::Rg, &["-L", "foo"]));
        assert!(!is_bare_file_list(Engine::Grep, &["-rn", "foo", "."]));
    }

    #[test]
    fn bare_file_list_rejects_other_shape_flags() {
        // Each of these changes or removes the path line, so the list must stay verbatim.
        assert!(!is_bare_file_list(Engine::Grep, &["-lc", "foo", "."]));
        assert!(!is_bare_file_list(Engine::Grep, &["-lZ", "foo", "."]));
        assert!(!is_bare_file_list(
            Engine::Grep,
            &["-l", "--null", "foo", "."]
        ));
        assert!(!is_bare_file_list(Engine::Grep, &["-lq", "foo", "."]));
        assert!(!is_bare_file_list(Engine::Rg, &["-l", "--json", "foo"]));
        assert!(!is_bare_file_list(Engine::Rg, &["--files", "--null"]));
        // `-e -l` is a pattern, not the list flag.
        assert!(!is_bare_file_list(Engine::Grep, &["-e", "-l", "."]));
    }

    // --- extract_pattern_path ---
    //
    // parse_cluster/ClusterResult were replaced by arg_tokenizer::tokenize; the
    // extract_pattern_path tests below exercise the same short-cluster/value-taking/`-e`
    // behavior end-to-end instead of unit-testing the internal cluster scanner directly.

    #[test]
    fn test_extract_simple() {
        let (patterns, paths, flags, _, _) = extract_pattern_path(&["foo", "src/"], Engine::Grep);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src/"]);
        assert!(flags.is_empty());
    }

    #[test]
    fn test_extract_engine_specific_long_value_flags() {
        // grep 3.11: `--include`/`--exclude-dir`/... require a separate value, and rg has no
        // such flags at all. Missing them made the glob the pattern and the pattern a file.
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["--include", "*.txt", "-r", "match", "."], Engine::Grep);
        assert_eq!(patterns, vec!["match"]);
        assert_eq!(paths, vec!["."]);
        assert_eq!(flags, vec!["--include", "*.txt", "-r"]);

        // grep's --color[=WHEN] attaches its value; rg's --color takes the next token.
        let (patterns, paths, _, _, _) =
            extract_pattern_path(&["--color", "match", "a.txt"], Engine::Grep);
        assert_eq!(patterns, vec!["match"]);
        assert_eq!(paths, vec!["a.txt"]);

        let (patterns, paths, _, _, _) =
            extract_pattern_path(&["--color", "never", "match", "a.txt"], Engine::Rg);
        assert_eq!(patterns, vec!["match"]);
        assert_eq!(paths, vec!["a.txt"]);
    }

    #[test]
    fn test_context_detection_covers_greps_numeric_shorthand() {
        // grep's `-1` is `--context=1`. Missing it dropped the `--` separators between
        // non-contiguous context blocks, so two far-apart hunks read as one run.
        assert!(first_token_is(Engine::Grep, "-1", is_context_token));
        assert!(first_token_is(Engine::Grep, "-12", is_context_token));
        assert!(first_token_is(Engine::Grep, "-C3", is_context_token));
        assert!(first_token_is(Engine::Grep, "--context", is_context_token));
        assert!(!first_token_is(Engine::Grep, "-n", is_context_token));

        let (_, _, _, _, detected) = extract_pattern_path(&["-1", "TODO", "f.txt"], Engine::Grep);
        assert!(detected.context);
    }

    #[test]
    fn test_help_short_circuit_respects_the_boundary_and_the_engine() {
        let asks = |engine: Engine, args: &[&str]| -> bool {
            asks_for_help(engine, &tokenize_search_args(args, engine))
        };

        assert!(asks(Engine::Grep, &["--version"]));
        // Past `--` it is the pattern to search for, not a request for the banner.
        assert!(!asks(Engine::Grep, &["--", "--version", "f.txt"]));
        // `-h` is rg's --help but grep's --no-filename.
        assert!(asks(Engine::Rg, &["-h"]));
        assert!(asks(Engine::Rg, &["--help"]));
        assert!(asks(Engine::Grep, &["--help"]));
        assert!(!asks(Engine::Grep, &["-h", "TODO", "f.txt"]));
        // `-V` is `--version`'s short spelling in both engines, alone or in a cluster.
        assert!(asks(Engine::Grep, &["-V"]));
        assert!(asks(Engine::Rg, &["-V"]));
        assert!(asks(Engine::Rg, &["-nV", "TODO"]));
        assert!(!asks(Engine::Rg, &["--", "-V"]));
    }

    #[test]
    fn test_rg_dash_zero_is_the_null_shape_flag() {
        // rg's `-0` is `--null`: rg joins each path to its line with a NUL, so RTK passes the
        // command through rather than regrouping it. grep's `--null` is `-Z` instead.
        assert!(has_format_flag(Engine::Rg, &["-0"]));
        assert!(has_format_flag(Engine::Rg, &["-n0"]));
        assert!(has_format_flag(Engine::Rg, &["--null"]));
        assert!(!has_format_flag(Engine::Grep, &["-0"]));
        assert!(has_format_flag(Engine::Grep, &["-Z"]));
        assert!(!has_format_flag(Engine::Rg, &["-Z"]));
        // A shape flag of one engine is not one of the other's.
        assert!(!has_format_flag(Engine::Grep, &["--json"]));
        assert!(!has_format_flag(Engine::Rg, &["--silent"]));
    }

    #[test]
    fn test_no_filename_is_honoured_at_display_not_forwarded() {
        // RTK forces `-H` so it can parse the output, so the user's `-h`/`--no-filename` has to
        // be applied when printing -- forwarded, it wins as the later flag, the NUL-separated
        // parse fails on every line, and the whole search runs a second time.
        let (_, _, flags, _, detected) =
            extract_pattern_path(&["--no-filename", "x", "a.txt"], Engine::Grep);
        assert_eq!(detected.show_file, Some(false));
        assert!(!flags.iter().any(|f| f == "--no-filename"));

        let (_, _, flags, _, detected) = extract_pattern_path(&["-ih", "x", "a.txt"], Engine::Grep);
        assert_eq!(detected.show_file, Some(false));
        assert_eq!(flags, vec!["-i"], "the rest of the cluster survives");

        // Both engines arbitrate the pair by last-one-wins, so RTK must too.
        let (_, _, _, _, detected) =
            extract_pattern_path(&["-h", "-H", "x", "a.txt"], Engine::Grep);
        assert_eq!(detected.show_file, Some(true));
        let (_, _, _, _, detected) =
            extract_pattern_path(&["-H", "-h", "x", "a.txt"], Engine::Grep);
        assert_eq!(detected.show_file, Some(false));
        let (_, _, _, _, detected) = extract_pattern_path(&["-Hh", "x", "a.txt"], Engine::Grep);
        assert_eq!(detected.show_file, Some(false), "within one cluster too");

        // rg's -N is its --no-line-number; withheld for the same reason as -h.
        let (_, _, flags, _, detected) = extract_pattern_path(&["-nN", "x", "a.txt"], Engine::Rg);
        assert!(!detected.show_line);
        assert!(!flags.iter().any(|f| f.contains('N')));
    }

    #[test]
    fn test_rg_unwraps_an_equals_attached_short_value_but_grep_does_not() {
        // rg accepts `-A=1` and strips the `=`; GNU grep answers "invalid context length
        // argument", so RTK must not normalise it for grep.
        let (_, _, flags, _, _) = extract_pattern_path(&["-A=1", "x", "a.txt"], Engine::Rg);
        assert_eq!(flags, vec!["-A", "1"]);

        let (_, _, flags, _, _) = extract_pattern_path(&["-A=1", "x", "a.txt"], Engine::Grep);
        assert_eq!(flags, vec!["-A", "=1"]);
    }

    #[test]
    fn test_extract_patterns_from_file_leaves_every_positional_a_path() {
        // `-f`/`--file` supplies the patterns like `-e` does. Taking the first positional as
        // the pattern instead left no path at all, so the engine read stdin (a hang) or walked
        // the cwd, and `rtk grep -f pats.txt a.txt` answered "no matches" for a file that had
        // one.
        for args in [
            vec!["-f", "pats.txt", "a.txt"],
            vec!["--file", "pats.txt", "a.txt"],
            vec!["-fpats.txt", "a.txt"],
            vec!["--file=pats.txt", "a.txt"],
        ] {
            let (patterns, paths, _, _, _) = extract_pattern_path(&args, Engine::Grep);
            assert!(patterns.is_empty(), "{args:?} -> {patterns:?}");
            assert_eq!(paths, vec!["a.txt"], "{args:?}");
        }
    }

    #[test]
    fn test_extract_engine_specific_short_value_flags() {
        // `-E` is grep's boolean --extended-regexp but rg's --encoding, which takes a value.
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["-E", "match", "a.txt"], Engine::Grep);
        assert_eq!(patterns, vec!["match"]);
        assert_eq!(paths, vec!["a.txt"]);
        assert_eq!(flags, vec!["-E"]);

        let (patterns, paths, _, _, _) =
            extract_pattern_path(&["-E", "utf8", "match", "a.txt"], Engine::Rg);
        assert_eq!(patterns, vec!["match"]);
        assert_eq!(paths, vec!["a.txt"]);
    }

    #[test]
    fn test_extract_with_bool_flag() {
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["-i", "foo", "src/"], Engine::Grep);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src/"]);
        assert_eq!(flags, vec!["-i"]);
    }

    #[test]
    fn test_extract_value_taking_flag() {
        // -A 2 must not steal "error" as its value
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["-A", "2", "error", "src"], Engine::Grep);
        assert_eq!(patterns, vec!["error"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["-A", "2"]);
    }

    #[test]
    fn test_extract_cluster_keeps_r() {
        // -rn: r kept, passed straight to grep
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["-rn", "foo", "src"], Engine::Grep);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["-rn"]);
    }

    #[test]
    fn test_extract_cluster_ending_in_e() {
        // -rne PATTERN: rn kept, e consumes PATTERN as the pattern
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["-rne", "PATTERN", "src"], Engine::Grep);
        assert_eq!(patterns, vec!["PATTERN"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["-rn"]);
    }

    #[test]
    fn test_extract_cluster_ending_in_value_flag() {
        // -rA 2: r kept as its own flag, A consumes 2 as context value
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["-rA", "2", "foo", "src"], Engine::Grep);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["-r", "-A", "2"]);
    }

    #[test]
    fn test_extract_multi_path() {
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["TODO", "src", "tests"], Engine::Grep);
        assert_eq!(patterns, vec!["TODO"]);
        assert_eq!(paths, vec!["src", "tests"]);
        assert!(flags.is_empty());
    }

    #[test]
    fn test_extract_glob_value() {
        // -g '*.md' must not steal "agent" as its value
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["-i", "x", "agent", "-g", "*.md"], Engine::Rg);
        assert_eq!(patterns, vec!["x"]);
        assert_eq!(paths, vec!["agent"]);
        assert_eq!(flags, vec!["-i", "-g", "*.md"]);
    }

    #[test]
    fn test_extract_e_flag() {
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["-e", "fn run", "src"], Engine::Grep);
        assert_eq!(patterns, vec!["fn run"]);
        assert_eq!(paths, vec!["src"]);
        assert!(flags.is_empty());
    }

    #[test]
    fn test_extract_multi_e() {
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["-e", "foo", "-e", "bar", "src"], Engine::Grep);
        assert_eq!(patterns, vec!["foo", "bar"]);
        assert_eq!(paths, vec!["src"]);
        assert!(flags.is_empty());
    }

    #[test]
    fn test_extract_dashdash_boundary() {
        // After --, args are positional even if they look like flags
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["--", "--version"], Engine::Grep);
        assert_eq!(patterns, vec!["--version"]);
        assert!(paths.is_empty());
        assert!(flags.is_empty());
    }

    #[test]
    fn test_extract_e_claims_literal_dash_dash() {
        // grep/rg -e -- means "the pattern is the literal string --", not the end-of-options
        // boundary (confirmed against both real grep and real rg).
        let (patterns, paths, flags, _, _) = extract_pattern_path(&["-e", "--", "f"], Engine::Grep);
        assert_eq!(patterns, vec!["--"]);
        assert_eq!(paths, vec!["f"]);
        assert!(flags.is_empty());

        let (patterns, paths, _, _, _) =
            extract_pattern_path(&["--regexp", "--", "f"], Engine::Grep);
        assert_eq!(patterns, vec!["--"]);
        assert_eq!(paths, vec!["f"]);
    }

    #[test]
    fn test_extract_no_args() {
        let (patterns, paths, flags, _, _) = extract_pattern_path::<&str>(&[], Engine::Grep);
        assert!(patterns.is_empty());
        assert!(paths.is_empty());
        assert!(flags.is_empty());
    }

    #[test]
    fn test_extract_default_path_empty() {
        // Caller is responsible for defaulting empty paths to ["."]
        let (patterns, paths, _, _, _) = extract_pattern_path(&["foo"], Engine::Grep);
        assert_eq!(patterns, vec!["foo"]);
        assert!(paths.is_empty());
    }

    #[test]
    fn test_extract_ending_e() {
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["-e", "foo", "-e", "bar", "src", "-e"], Engine::Grep);
        assert_eq!(patterns, vec!["foo", "bar"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["-e"]);
    }

    // --- inline short flag values (Bug 5) ---

    #[test]
    fn test_extract_inline_e_value() {
        // -ecarrot: e hits at j=0, inline="carrot", no r-stripping on value
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["-ecarrot", "file"], Engine::Grep);
        assert_eq!(patterns, vec!["carrot"]);
        assert_eq!(paths, vec!["file"]);
        assert!(flags.is_empty());
    }

    #[test]
    fn test_extract_inline_e_value_no_rstrip() {
        // -ecarrot: the 'r' in "carrot" must NOT be stripped (it's value, not a flag)
        let (patterns, _, _, _, _) = extract_pattern_path(&["-ecarrot", "file"], Engine::Grep);
        assert_eq!(
            patterns,
            vec!["carrot"],
            "r in inline value must not be stripped"
        );
    }

    #[test]
    fn test_extract_inline_g_value() {
        // -g*.rs: g hits at j=0, inline="*.rs", no r-stripping on value
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["aaa", "sub", "-g*.rs"], Engine::Rg);
        assert_eq!(patterns, vec!["aaa"]);
        assert_eq!(paths, vec!["sub"]);
        assert_eq!(flags, vec!["-g", "*.rs"]);
    }

    #[test]
    fn test_extract_inline_g_value_no_rstrip() {
        // -g*.rs: the 'r' in "*.rs" must NOT be stripped
        let (_, _, flags, _, _) = extract_pattern_path(&["aaa", "sub", "-g*.rs"], Engine::Rg);
        assert!(
            flags.contains(&"*.rs".to_string()),
            "r in glob value must not be stripped"
        );
    }

    // --- long value-taking flags (Bug 5) ---

    #[test]
    fn test_extract_long_glob_value() {
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["compact", "sub", "--glob", "*.md"], Engine::Rg);
        assert_eq!(patterns, vec!["compact"]);
        assert_eq!(paths, vec!["sub"]);
        assert_eq!(flags, vec!["--glob", "*.md"]);
    }

    #[test]
    fn test_extract_long_max_count() {
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["--max-count", "1", "fn", "file"], Engine::Grep);
        assert_eq!(patterns, vec!["fn"]);
        assert_eq!(paths, vec!["file"]);
        assert_eq!(flags, vec!["--max-count", "1"]);
    }

    #[test]
    fn test_extract_short_type() {
        // -t rust: type filter, value must not become pattern
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["-t", "rust", "fn", "src"], Engine::Rg);
        assert_eq!(patterns, vec!["fn"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["-t", "rust"]);
    }

    #[test]
    fn test_extract_short_max_depth() {
        // -d 3: max-depth, value must not become pattern
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["-d", "3", "foo", "src"], Engine::Grep);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["-d", "3"]);
    }

    #[test]
    fn test_extract_short_max_columns() {
        // -M 120: max-columns, value must not become pattern
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["-M", "120", "foo", "src"], Engine::Rg);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["-M", "120"]);
    }

    #[test]
    fn test_extract_long_regexp() {
        // --regexp is the long form of -e; value goes to patterns
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["--regexp", "fn run", "src"], Engine::Grep);
        assert_eq!(patterns, vec!["fn run"]);
        assert_eq!(paths, vec!["src"]);
        assert!(flags.is_empty());
    }

    #[test]
    fn test_extract_long_regexp_multi() {
        // --regexp can be combined with -e
        let (patterns, paths, _, _, _) =
            extract_pattern_path(&["--regexp", "foo", "-e", "bar", "src"], Engine::Grep);
        assert_eq!(patterns, vec!["foo", "bar"]);
        assert_eq!(paths, vec!["src"]);
    }

    #[test]
    fn test_extract_long_ignore_file() {
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["--ignore-file", ".myignore", "foo", "src"], Engine::Rg);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["--ignore-file", ".myignore"]);
    }

    #[test]
    fn test_extract_long_engine() {
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["--engine", "pcre2", "foo", "src"], Engine::Rg);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["--engine", "pcre2"]);
    }

    #[test]
    fn test_extract_long_type_clear() {
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["--type-clear", "rust", "foo", "src"], Engine::Rg);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["--type-clear", "rust"]);
    }

    #[test]
    fn test_extract_long_path_separator() {
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["--path-separator", "/", "foo", "src"], Engine::Rg);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["--path-separator", "/"]);
    }

    #[test]
    fn test_extract_long_flag_inline_eq_passthrough() {
        // --glob=*.rs is one token (inline =): passes through as-is, not consumed as pair
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["foo", "src", "--glob=*.rs"], Engine::Grep);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["--glob=*.rs"]);
    }

    // --- has_format_flag additions ---

    #[test]
    fn test_format_flag_detects_count_matches() {
        assert!(has_format_flag(Engine::Rg, &["--count-matches"]));
    }

    #[test]
    fn test_format_flag_detects_json() {
        assert!(has_format_flag(Engine::Rg, &["--json"]));
    }

    #[test]
    fn test_format_flag_detects_passthru() {
        assert!(has_format_flag(Engine::Rg, &["--passthru"]));
    }

    #[test]
    fn test_format_flag_detects_files() {
        assert!(has_format_flag(Engine::Rg, &["--files"]));
    }

    // --- truncation accuracy ---

    #[test]
    fn test_grep_overflow_uses_uncapped_total() {
        // Confirm the grep overflow invariant: matches vec is never capped before overflow calc.
        // If total_matches > per_file, overflow = total_matches - per_file (not capped).
        // This documents that the search filter avoids the diff_cmd bug (cap at N then compute N-10).
        let per_file = config::limits().grep_max_per_file;
        let total_matches = per_file + 42;
        let overflow = total_matches - per_file;
        assert_eq!(overflow, 42, "overflow must equal true suppressed count");
        // Demonstrate why capping before subtraction is wrong:
        let hypothetical_cap = per_file + 5;
        let capped = total_matches.min(hypothetical_cap);
        let wrong_overflow = capped - per_file;
        assert_ne!(
            wrong_overflow, overflow,
            "capping before subtraction gives wrong overflow"
        );
    }

    // --- format flag detection ---

    #[test]
    fn test_format_flag_detects_count() {
        assert!(has_format_flag(Engine::Grep, &["-c"]));
        assert!(has_format_flag(Engine::Grep, &["--count"]));
    }

    #[test]
    fn test_format_flag_detects_files_with_matches() {
        assert!(has_format_flag(Engine::Grep, &["-l"]));
        assert!(has_format_flag(Engine::Grep, &["--files-with-matches"]));
    }

    #[test]
    fn test_format_flag_detects_files_without_match() {
        assert!(has_format_flag(Engine::Grep, &["-L"]));
        assert!(has_format_flag(Engine::Grep, &["--files-without-match"]));
    }

    #[test]
    fn test_format_flag_is_engine_aware_for_ambiguous_short_letters() {
        assert!(has_format_flag(Engine::Grep, &["-L"]));
        assert!(!has_format_flag(Engine::Rg, &["-L"]));

        assert!(has_format_flag(Engine::Grep, &["-z"]));
        assert!(!has_format_flag(Engine::Rg, &["-z"]));

        // Unambiguous shape letters still agree across engines.
        assert!(has_format_flag(Engine::Rg, &["-c"]));
        assert!(has_format_flag(Engine::Rg, &["-l"]));
        assert!(has_format_flag(Engine::Rg, &["-o"]));
        assert!(has_format_flag(Engine::Rg, &["-q"]));
        assert!(has_format_flag(Engine::Rg, &["-b"]));
    }

    #[test]
    fn test_dash_capital_t_is_engine_aware() {
        let (patterns, paths, _, _, _) =
            extract_pattern_path(&["-T", "pattern", "file.txt"], Engine::Grep);
        assert_eq!(patterns, vec!["pattern"]);
        assert_eq!(paths, vec!["file.txt"]);

        // Rg's -T genuinely does take a value (a file type to exclude).
        let (patterns, paths, _, _, _) =
            extract_pattern_path(&["-T", "markdown", "pattern", "src"], Engine::Rg);
        assert_eq!(patterns, vec!["pattern"]);
        assert_eq!(paths, vec!["src"]);
    }

    #[test]
    fn test_dash_r_is_engine_aware() {
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["-rREPLACEMENT", "pattern", "src"], Engine::Rg);
        assert_eq!(patterns, vec!["pattern"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["-r".to_string(), "REPLACEMENT".to_string()]);

        // Grep's -r/-R remain plain boolean flags, clustering as before.
        let (patterns, paths, flags, _, _) =
            extract_pattern_path(&["-rn", "foo", "src"], Engine::Grep);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["-rn".to_string()]);
    }

    #[test]
    fn test_detected_flags_ignore_a_value_taking_flags_own_value() {
        let (_, _, _, _, detected) =
            extract_pattern_path(&["--replace", "-Chart", "pattern", "src"], Engine::Rg);
        assert!(
            !detected.context,
            "--replace's value must not be misread as a -C context flag"
        );

        // Same for show_file's -H/-r/-R and show_line's -n/-N letters.
        let (_, _, _, _, detected) =
            extract_pattern_path(&["--replace", "-Hart", "pattern", "src"], Engine::Rg);
        assert_eq!(
            detected.show_file, None,
            "--replace's value must not trigger -H"
        );

        let (_, _, _, _, detected) =
            extract_pattern_path(&["--replace", "-normal", "pattern", "src"], Engine::Rg);
        assert!(!detected.show_line, "--replace's value must not trigger -n");

        // A genuine short context/show-file/show-line flag is still detected correctly.
        let (_, _, _, _, detected) =
            extract_pattern_path(&["-C", "3", "pattern", "src"], Engine::Grep);
        assert!(detected.context);
        let (_, _, _, _, detected) = extract_pattern_path(&["-H", "pattern", "src"], Engine::Grep);
        assert_eq!(detected.show_file, Some(true));
        let (_, _, _, _, detected) = extract_pattern_path(&["-n", "pattern", "src"], Engine::Grep);
        assert!(detected.show_line);
    }

    #[test]
    fn test_format_flag_detects_only_matching() {
        assert!(has_format_flag(Engine::Grep, &["-o"]));
        assert!(has_format_flag(Engine::Grep, &["--only-matching"]));
    }

    #[test]
    fn test_format_flag_detects_null() {
        assert!(has_format_flag(Engine::Grep, &["-Z"]));
        assert!(has_format_flag(Engine::Grep, &["--null"]));
    }

    #[test]
    fn test_format_flag_ignores_normal_flags() {
        assert!(!has_format_flag(Engine::Grep, &["-i", "-w", "-A", "3"]));
    }

    #[test]
    fn test_format_flag_ignores_value_of_value_taking_flag() {
        // Regression: has_format_flag used to be its own mini-tokenizer that scanned every raw
        // arg string independently, with no notion of "this token is another flag's value."
        // `-e --json` means "--json" is -e's pattern argument (both tables take a value for
        // true), not the real --json format flag -- but the old per-arg scan matched "--json"
        // regardless of position.
        assert!(!has_format_flag(Engine::Rg, &["-e", "--json"]));
        // Same for the long-flag form of a value-taking option.
        assert!(!has_format_flag(Engine::Grep, &["--regexp", "--quiet"]));
    }

    #[test]
    fn test_extract_pattern_path_has_format_flag_matches_single_pass() {
        // extract_pattern_path computes has_format_flag from its own token pass instead of
        // tokenizing the reconstructed `flags` strings a second time; pin that it agrees with
        // has_format_flag's own (test-only) from-scratch computation on representative cases.
        let (_, _, _, has_format, _) = extract_pattern_path(&["foo", "src", "-q"], Engine::Grep);
        assert!(has_format, "-q (quiet) should be detected");

        let (_, _, _, has_format, _) = extract_pattern_path(&["foo", "src", "-rl"], Engine::Grep);
        assert!(has_format, "-l inside the -rl cluster should be detected");

        let (_, _, _, has_format, _) = extract_pattern_path(&["foo", "src", "--json"], Engine::Rg);
        assert!(has_format, "--json should be detected");

        let (_, _, _, has_format, _) = extract_pattern_path(&["-e", "--json", "src"], Engine::Rg);
        assert!(
            !has_format,
            "-e's value must not be misread as the real --json flag"
        );

        let (_, _, _, has_format, _) =
            extract_pattern_path(&["foo", "src", "-i", "-w"], Engine::Grep);
        assert!(!has_format, "plain boolean flags aren't format flags");
    }

    #[test]
    fn test_format_flag_detects_clusters() {
        // clustered minimal forms must route to passthrough, not GROUP
        assert!(has_format_flag(Engine::Grep, &["-rl"]));
        assert!(has_format_flag(Engine::Grep, &["-rc"]));
        assert!(has_format_flag(Engine::Grep, &["-rq"]));
        assert!(has_format_flag(Engine::Grep, &["-rln"]));
        assert!(has_format_flag(Engine::Grep, &["-cr"]));
    }

    #[test]
    fn test_format_flag_detects_quiet_and_shape() {
        assert!(has_format_flag(Engine::Grep, &["-q"]));
        assert!(has_format_flag(Engine::Grep, &["--quiet"]));
        assert!(has_format_flag(Engine::Grep, &["--silent"]));
        assert!(has_format_flag(Engine::Grep, &["-b"]));
        assert!(has_format_flag(Engine::Grep, &["--byte-offset"]));
        assert!(has_format_flag(Engine::Rg, &["--column"]));
        assert!(has_format_flag(Engine::Rg, &["--vimgrep"]));
        assert!(has_format_flag(Engine::Grep, &["-z"]));
        assert!(has_format_flag(Engine::Grep, &["--null-data"]));
    }

    #[test]
    fn test_format_flag_compresses_default_and_context() {
        // compressible forms must NOT passthrough
        assert!(!has_format_flag(Engine::Grep, &["-rn"]));
        assert!(!has_format_flag(Engine::Grep, &["-A", "3"]));
        assert!(!has_format_flag(Engine::Grep, &["-v"]));
        assert!(!has_format_flag(Engine::Grep, &["-rin"]));
    }

    /// What production computes for these args, so a change to the real detector shows up here
    /// rather than only in a test-only twin of it.
    fn detected(args: &[&str]) -> DetectedFlags {
        detected_for(Engine::Grep, args)
    }

    /// Whether `question` holds for the first token of `arg`, read with `engine`'s grammar.
    fn first_token_is(engine: Engine, arg: &str, question: fn(Engine, &Token<'_>) -> bool) -> bool {
        let args = [arg];
        let tokens = tokenize_search_args(&args, engine);
        question(engine, &tokens[0])
    }

    fn detected_for(engine: Engine, args: &[&str]) -> DetectedFlags {
        let mut with_pattern = vec!["pattern"];
        with_pattern.extend_from_slice(args);
        extract_pattern_path(&with_pattern, engine).4
    }

    #[test]
    fn show_line_is_off_without_an_explicit_request() {
        assert!(!detected(&[]).show_line);
        assert!(!detected(&["-i"]).show_line);
        assert!(!detected(&["-r"]).show_line);
        assert!(!detected(&["-A", "3"]).show_line);
    }

    #[test]
    fn show_line_honours_n_in_every_spelling() {
        assert!(detected(&["-n"]).show_line);
        assert!(detected(&["--line-number"]).show_line);
        assert!(detected(&["-rn"]).show_line);
        assert!(detected(&["-in"]).show_line);
    }

    #[test]
    fn show_line_is_off_when_explicitly_negated() {
        // `-n` has to be present, or the assertion holds whether or not the negation works.
        assert!(detected_for(Engine::Rg, &["-n"]).show_line);
        assert!(!detected_for(Engine::Rg, &["-n", "-N"]).show_line);
        assert!(!detected_for(Engine::Rg, &["-n", "--no-line-number"]).show_line);
    }

    #[test]
    fn grep_initial_tab_is_a_shape_flag_in_both_spellings() {
        // `-T` pads and tabs every match line, so RTK's forced `-H --null -n` parse reads
        // nothing back and leaked the injected flags -- filename, a raw NUL and the line
        // number -- straight into the output.
        assert!(first_token_is(Engine::Grep, "-T", is_format_flag_token));
        // ripgrep's -T is --type-not, a value-taking flag, not a shape flag.
        assert!(!first_token_is(Engine::Rg, "-T", is_format_flag_token));
        assert!(first_token_is(
            Engine::Grep,
            "--initial-tab",
            is_format_flag_token
        ));
        assert!(!first_token_is(
            Engine::Rg,
            "--initial-tab",
            is_format_flag_token
        ));
    }

    #[test]
    fn grep_does_not_claim_ripgrep_only_line_number_negations() {
        // Real grep 3.12 exits 2 on both spellings; swallowing them would report a match for a
        // command the engine refuses to run.
        for negation in ["-N", "--no-line-number"] {
            let (_, _, flags, _, detected) =
                extract_pattern_path(&["pattern", "-n", negation], Engine::Grep);
            assert!(
                detected.show_line,
                "{negation} is not grep's, so -n still stands"
            );
            assert!(
                flags.iter().any(|f| f == negation),
                "{negation} must reach grep"
            );
        }
    }

    #[test]
    fn recursion_does_not_outrank_an_explicit_no_filename() {
        // Real grep: `-hr` and `-rh` both drop the prefix -- `-r` only makes the search span
        // several files, it is not the counterpart of `-h` the way `-H` is.
        assert_eq!(detected(&["-rh"]).show_file, Some(false));
        assert_eq!(detected(&["-hr"]).show_file, Some(false));
        assert_eq!(detected(&["-h", "-r"]).show_file, Some(false));
        assert_eq!(detected(&["-rH"]).show_file, Some(true));
        assert_eq!(detected(&["-Hr"]).show_file, Some(true));
    }

    #[test]
    fn recursion_alone_is_not_a_filename_request() {
        for args in [
            &["-r"][..],
            &["-R"][..],
            &["--recursive"][..],
            &["--dereference-recursive"][..],
        ] {
            let d = detected(args);
            assert_eq!(d.show_file, None, "{args:?} is not an explicit request");
            assert!(d.recursive, "{args:?} must feed show_file's fallback");
        }
        // ripgrep's `-r` is `--replace`, so its value must not be read as recursion.
        assert!(!detected_for(Engine::Rg, &["-r", "X"]).recursive);
    }

    /// GNU grep 3.12: `-d recurse` is `-r` (`--help` says of `-r` "like --directories=recurse"),
    /// in every spelling of the flag and for any prefix of `recurse` that names it alone; `read`
    /// and `skip` are not recursion, and the last of `-r`, `-R` and `-d` sets the action.
    #[test]
    fn directories_recurse_is_recursion() {
        for args in [
            &["-d", "recurse"][..],
            &["-drecurse"][..],
            &["--directories=recurse"][..],
            &["--directories", "recurse"][..],
            &["-d", "rec"][..],
            &["-nd", "recurse"][..],
            &["-d", "read", "-r"][..],
            &["-d", "skip", "-R"][..],
        ] {
            let d = detected(args);
            assert!(d.recursive, "{args:?} recurses");
            assert_eq!(d.show_file, None, "{args:?} is not an explicit request");
        }
        for args in [
            &["-d", "read"][..],
            &["-d", "skip"][..],
            &["--directories=read"][..],
            &["-d", "re"][..],
            &["-d", "=recurse"][..],
            &["-d"][..],
            &["-d", "read", "-d", "skip"][..],
        ] {
            assert!(!detected(args).recursive, "{args:?} does not recurse");
        }
        // ripgrep's `-d` is `--max-depth`.
        assert!(!detected_for(Engine::Rg, &["-d", "recurse"]).recursive);
    }

    #[test]
    fn recursion_keeps_the_filename_default_under_a_later_directory_action() {
        for args in [
            &["-r", "-d", "read"][..],
            &["-r", "-d", "skip"][..],
            &["-R", "-d", "read"][..],
            &["-rd", "skip"][..],
            &["-rnd", "read"][..],
            &["--recursive", "--directories=read"][..],
            &["--dereference-recursive", "--directories", "skip"][..],
            &["-d", "recurse", "-d", "read"][..],
            &["-d", "recurse", "-d", "skip"][..],
        ] {
            let d = detected(args);
            assert!(d.recursive, "{args:?} keeps the filename default");
            assert_eq!(d.show_file, None, "{args:?} is not an explicit request");
        }
        assert_eq!(detected(&["-r", "-d", "read", "-h"]).show_file, Some(false));
        assert_eq!(detected(&["-h", "-r", "-d", "read"]).show_file, Some(false));
        assert!(!detected_for(Engine::Rg, &["-r", "X", "-d", "1"]).recursive);
    }

    /// Recursion prefixes the filename for every operand, as BSD grep does: a lone file as well
    /// as a directory or no operand at all.
    #[test]
    fn recursion_prefixes_every_operand() {
        let dir = [std::env::temp_dir().to_string_lossy().into_owned()];
        let lone = ["Cargo.toml".to_string()];
        assert!(wants_show_file(&lone, true), "a lone file");
        assert!(!wants_show_file(&lone, false), "a lone file, no recursion");
        assert!(wants_show_file(&dir, true), "a directory");
        assert!(
            wants_show_file(&[], true),
            "no operand walks the working directory"
        );
        assert!(
            !wants_show_file(&[], false),
            "no operand, no recursion: stdin"
        );
        assert!(wants_show_file(&dir, false), "a directory prefixes anyway");
    }

    #[test]
    fn match_block_stays_fully_qualified() {
        let entries = vec![
            (3usize, true, "line 3 needle".to_string()),
            (4usize, false, "line 4 context".to_string()),
        ];
        let block = match_block("src/deep/file.rs", &entries);
        assert_eq!(
            block,
            "src/deep/file.rs:3:line 3 needle\nsrc/deep/file.rs-4-line 4 context\n"
        );
    }

    #[test]
    fn match_block_keeps_position_when_display_drops_it() {
        assert!(!detected(&[]).show_line);
        let entries = vec![(42usize, true, "hit".to_string())];
        assert_eq!(match_block("f.txt", &entries), "f.txt:42:hit\n");
    }

    // Verify line numbers are always enabled in the engine invocation (parse_flags).
    // The -n/--line-numbers clap flag in main.rs is a no-op accepted for compat.
    #[test]
    fn test_rg_always_has_line_numbers() {
        // engine_capture always passes "-n" to the engine via parse_flags().
        // This test documents that -n is built-in, so the clap flag is safe to ignore.
        let mut cmd = resolved_command("rg");
        cmd.args(["-n", "--no-heading", "NONEXISTENT_PATTERN_12345", "."]);
        // If rg is available, it should accept -n without error (exit 1 = no match, not error)
        if let Ok(output) = cmd.output() {
            assert!(
                output.status.code() == Some(1) || output.status.success(),
                "rg -n should be accepted"
            );
        }
        // If rg is not installed, skip gracefully (test still passes)
    }

    // --- issues #1436 / #1613: parse_match_line robustness (single-file colon misparse) ---
    // Input shape is `file\0line[:-]content` (rg --null / grep -Z).

    #[test]
    fn test_parse_match_line_simple() {
        let line = "file.php\x0010:use Foo\\Bar;";
        let (file, line_num, is_match, content) = parse_match_line(line).unwrap();
        assert_eq!(file, "file.php");
        assert_eq!(line_num, 10);
        assert!(is_match);
        assert_eq!(content, "use Foo\\Bar;");
    }

    // Issue #1436 reproducer: content with `::` must not split into a phantom
    // file bucket. With NUL separation between file and line:content, content
    // colons are irrelevant to the parser.
    #[test]
    fn test_parse_match_line_content_with_double_colon() {
        let line = "externalImportShell.class.php\x0081:        $this->queueProcessModel = ClassRegistry::init('Collections.QueueProcess');";
        let (file, line_num, is_match, content) = parse_match_line(line).unwrap();
        assert_eq!(file, "externalImportShell.class.php");
        assert_eq!(line_num, 81);
        assert!(is_match);
        assert_eq!(
            content,
            "        $this->queueProcessModel = ClassRegistry::init('Collections.QueueProcess');"
        );
    }

    // Windows abs-path safety: drive letter + backslashes must not break the
    // parser. The NUL separator makes the file portion unambiguous.
    #[test]
    fn test_parse_match_line_windows_path() {
        let line = "C:\\src\\file.rs\x0042:fn main() {}";
        let (file, line_num, is_match, content) = parse_match_line(line).unwrap();
        assert_eq!(file, r"C:\src\file.rs");
        assert_eq!(line_num, 42);
        assert!(is_match);
        assert_eq!(content, "fn main() {}");
    }

    // Filenames containing `:digits:` (which would fool a greedy `:` parser)
    // must still parse correctly under NUL separation.
    #[test]
    fn test_parse_match_line_filename_with_colons() {
        let line = "badly_named:52:file.txt\x001:xxx";
        let (file, line_num, is_match, content) = parse_match_line(line).unwrap();
        assert_eq!(file, "badly_named:52:file.txt");
        assert_eq!(line_num, 1);
        assert!(is_match);
        assert_eq!(content, "xxx");
    }

    // Content that itself contains `:digits:` (e.g. log lines, port numbers,
    // line-number-like substrings) must not confuse the parser.
    #[test]
    fn test_parse_match_line_content_with_digit_colons() {
        let line = "log.txt\x007:debug: counter is :42: now";
        let (file, line_num, is_match, content) = parse_match_line(line).unwrap();
        assert_eq!(file, "log.txt");
        assert_eq!(line_num, 7);
        assert!(is_match);
        assert_eq!(content, "debug: counter is :42: now");
    }

    #[test]
    fn test_parse_match_line_malformed_returns_none() {
        // No NUL separator (e.g. rg/grep invoked without --null/-Z, or a
        // context line written with `-`).
        assert!(parse_match_line("file.rs:1:content").is_none());
        assert!(parse_match_line("not a match line").is_none());
        // Missing line number after NUL
        assert!(parse_match_line("file.rs\x00fn foo()").is_none());
        // Empty
        assert!(parse_match_line("").is_none());
    }

    #[test]
    fn test_parse_match_line_empty_content() {
        let line = "file.rs\x007:";
        let (file, line_num, is_match, content) = parse_match_line(line).unwrap();
        assert_eq!(file, "file.rs");
        assert_eq!(line_num, 7);
        assert!(is_match);
        assert_eq!(content, "");
    }

    // Context line: separator is `-` → is_match==false
    #[test]
    fn test_parse_match_line_context_line() {
        let line = "file.txt\x004-after1";
        let (file, line_num, is_match, content) = parse_match_line(line).unwrap();
        assert_eq!(file, "file.txt");
        assert_eq!(line_num, 4);
        assert!(!is_match, "dash separator must yield is_match==false");
        assert_eq!(content, "after1");
    }

    // --- unparsed_signal ---

    #[test]
    fn test_unparsed_signal_parseable_lines_yield_zero() {
        // NUL-separated match lines all parse → signal == 0
        let stdout = "file.txt\x001:hello\nfile.txt\x002:world\n";
        assert_eq!(unparsed_signal(stdout), 0);
    }

    #[test]
    fn test_unparsed_signal_context_separator_not_counted() {
        // The `--` context separator emitted by rg/grep between match groups
        // must not be counted as an unparsed line.
        let stdout = "file.txt\x001:hello\n--\nfile.txt\x003:world\n";
        assert_eq!(unparsed_signal(stdout), 0);
    }

    #[test]
    fn test_unparsed_signal_empty_line_not_counted() {
        let stdout = "file.txt\x001:hello\n\nfile.txt\x002:world\n";
        assert_eq!(unparsed_signal(stdout), 0);
    }

    #[test]
    fn test_unparsed_signal_bare_colon_line_counted() {
        // A line like "file.rs:1:content" (no NUL) is what --heading or
        // --no-filename output looks like — it must be counted.
        let stdout = "file.rs:1:content\n";
        assert_eq!(unparsed_signal(stdout), 1);
    }

    #[test]
    fn test_unparsed_signal_binary_notice_counted() {
        // rg emits "Binary file foo matches" for binary files; no NUL → counted.
        let stdout = "Binary file foo matches\n";
        assert_eq!(unparsed_signal(stdout), 1);
    }

    #[test]
    fn test_unparsed_signal_context_lines_parse_ok() {
        // Context lines (dash separator) parse via the updated regex → not counted.
        let stdout =
            "file.txt\x003-context_before\nfile.txt\x004:match\nfile.txt\x005-context_after\n";
        assert_eq!(unparsed_signal(stdout), 0);
    }

    // --- has_context_flag ---

    #[test]
    fn test_has_context_flag_short() {
        let f = |args: &[&str]| -> bool { detected(args).context };
        assert!(f(&["-A", "3"]));
        assert!(f(&["-B", "2"]));
        assert!(f(&["-C", "1"]));
        assert!(!f(&["-rn"]));
        assert!(!f(&["-i", "-w"]));
    }

    #[test]
    fn test_has_context_flag_long() {
        let f = |args: &[&str]| -> bool { detected(args).context };
        assert!(f(&["--after-context", "3"]));
        assert!(f(&["--before-context", "2"]));
        assert!(f(&["--context", "1"]));
        assert!(f(&["--after-context=3"]));
        assert!(f(&["--before-context=2"]));
        assert!(f(&["--context=1"]));
        assert!(!f(&["--color", "auto"]));
    }

    #[test]
    fn test_is_unsupported_parse_flag_stderr() {
        assert!(is_unsupported_parse_flag_stderr(
            "/bin/grep: unrecognized option: null\nBusyBox v1.36.1"
        ));
        assert!(is_unsupported_parse_flag_stderr(
            "grep: invalid option -- 'I'"
        ));
        assert!(is_unsupported_parse_flag_stderr(
            "grep: illegal option -- I"
        ));
        assert!(!is_unsupported_parse_flag_stderr(
            "grep: missing.txt: No such file or directory"
        ));
    }

    #[test]
    fn test_grep_grammar_matches_its_table() {
        assert_takes_value_table(
            &GREP_GRAMMAR,
            &[
                (
                    TokenKind::Long,
                    &[
                        "after-context",
                        "before-context",
                        "binary-files",
                        "context",
                        "devices",
                        "directories",
                        "exclude",
                        "exclude-dir",
                        "exclude-from",
                        "file",
                        "group-separator",
                        "include",
                        "label",
                        "max-count",
                        "regexp",
                    ],
                    Some(ValueSpec::value().claiming_dash_dash()),
                ),
                (
                    TokenKind::Short,
                    &["A", "B", "C", "D", "d", "e", "f", "m", "X"],
                    Some(ValueSpec::value().claiming_dash_dash()),
                ),
                (
                    TokenKind::Long,
                    &[
                        "byte-offset",
                        "count",
                        "dereference-recursive",
                        "files-with-matches",
                        "files-without-match",
                        "help",
                        "initial-tab",
                        "line-number",
                        "no-filename",
                        "null",
                        "null-data",
                        "only-matching",
                        "quiet",
                        "recursive",
                        "silent",
                        "version",
                        "with-filename",
                    ],
                    None,
                ),
                (
                    TokenKind::Short,
                    &[
                        "b", "c", "H", "h", "L", "l", "n", "o", "q", "R", "r", "T", "V", "Z", "z",
                    ],
                    None,
                ),
            ],
        );
    }

    #[test]
    fn test_rg_grammar_matches_its_table() {
        assert_takes_value_table(
            &RG_GRAMMAR,
            &[
                (
                    TokenKind::Long,
                    &[
                        "after-context",
                        "before-context",
                        "color",
                        "colors",
                        "context",
                        "context-separator",
                        "dfa-size-limit",
                        "encoding",
                        "engine",
                        "field-context-separator",
                        "field-match-separator",
                        "file",
                        "generate",
                        "glob",
                        "hostname-bin",
                        "hyperlink-format",
                        "iglob",
                        "ignore-file",
                        "max-columns",
                        "max-count",
                        "max-depth",
                        "max-filesize",
                        "path-separator",
                        "pre",
                        "pre-glob",
                        "regex-size-limit",
                        "regexp",
                        "replace",
                        "sort",
                        "sortr",
                        "threads",
                        "type",
                        "type-add",
                        "type-clear",
                        "type-not",
                    ],
                    Some(ValueSpec::value().claiming_dash_dash()),
                ),
                (
                    TokenKind::Short,
                    &[
                        "A", "B", "C", "d", "E", "e", "f", "g", "j", "M", "m", "r", "T", "t",
                    ],
                    Some(ValueSpec::value().claiming_dash_dash()),
                ),
                (
                    TokenKind::Long,
                    &[
                        "byte-offset",
                        "column",
                        "count",
                        "count-matches",
                        "files",
                        "files-with-matches",
                        "files-without-match",
                        "help",
                        "json",
                        "line-number",
                        "no-filename",
                        "no-line-number",
                        "null",
                        "null-data",
                        "only-matching",
                        "passthru",
                        "quiet",
                        "version",
                        "vimgrep",
                        "with-filename",
                    ],
                    None,
                ),
                (
                    TokenKind::Short,
                    &["0", "b", "c", "H", "h", "I", "l", "N", "n", "o", "q", "V"],
                    None,
                ),
            ],
        );
    }

    // --- #3392: bounded streaming SearchCollector tests ---

    fn feed_lines(collector: &mut SearchCollector, lines: &[String]) {
        for line in lines {
            if collector.feed_line(line, false).is_break() {
                break;
            }
        }
    }

    #[test]
    fn collector_small_uncapped_search_matches_plain_format() {
        let mut collector = SearchCollector::new(
            80,
            200,
            25,
            true,
            None,
            "hit".to_string(),
            CollectorCaps::default(),
        );
        let lines = vec![
            "a.rs\x001:first hit".to_string(),
            "a.rs\x002-context after".to_string(),
            "--".to_string(),
            "a.rs\x0010:second hit".to_string(),
        ];
        feed_lines(&mut collector, &lines);
        assert!(!collector.unparsed);
        assert_eq!(collector.total_matches, 2);
        assert_eq!(collector.total_files(), 1);
        assert!(collector.plain_raw.is_some());

        let out = collector.finish(false, true);
        assert_eq!(out, "1:first hit\n2-context after\n--\n10:second hit\n");
    }

    #[test]
    fn collector_bounds_memory_and_preserves_exact_counts_on_high_output() {
        let caps = CollectorCaps {
            raw_cap: 16 * 1024,
            per_file_tee_cap: 512,
            total_per_file_tee_cap: 2048,
            skipped_tee_cap: 1024,
        };
        let mut collector = SearchCollector::new(
            80,
            10, // max_results
            3,  // per_file
            false,
            None,
            "NEEDLE".to_string(),
            caps,
        );

        // 50 files * 200 matches = 10,000 matches (well above caps & display limits).
        let payload = "x".repeat(90);
        for f in 0..50 {
            let file = format!("dir/file_{f:03}.rs");
            for line_num in 1..=200 {
                let line = format!("{file}\x00{line_num}:NEEDLE {payload}");
                let flow = collector.feed_line(&line, false);
                assert!(flow.is_continue());
            }
        }

        assert_eq!(collector.total_matches, 10_000);
        assert_eq!(collector.total_files(), 50);
        assert!(
            collector.by_file.len() <= 10,
            "by_file must stay bounded by max_results"
        );
        assert!(
            collector.plain_raw.is_none(),
            "plain_raw must be dropped once capped & larger than rtk_output"
        );
        assert!(
            collector.total_per_file_tee_bytes <= caps.total_per_file_tee_cap,
            "per-file tee bytes must stay within cap"
        );
        assert!(
            collector.skipped_tee.len() <= caps.skipped_tee_cap,
            "skipped tee bytes must stay within cap"
        );

        let out = crate::core::user_env::with_vars(&[("RTK_RECALL", Some("0"))], || {
            collector.finish(true, true)
        });
        assert!(
            out.starts_with("10000 matches in 50 files:\n\n"),
            "header must keep exact counts:\n{out}"
        );
        // 10 max_results with 3 per_file => files 0,1,2 show 3 each (9), file 3 shows 1 (total 10),
        // leaving 46 skipped files.
        assert!(out.contains("  +197 more in dir/file_000.rs\n"), "{out}");
        assert!(out.contains("  +199 more in dir/file_003.rs\n"), "{out}");
        assert!(out.contains("+46 more files\n"), "{out}");
    }

    #[test]
    fn collector_evicts_larger_filenames_when_files_arrive_out_of_order() {
        let caps = CollectorCaps {
            raw_cap: 16 * 1024,
            per_file_tee_cap: 512,
            total_per_file_tee_cap: 2048,
            skipped_tee_cap: 1024,
        };
        let mut collector = SearchCollector::new(
            80,
            2, // max_results => only 2 alphabetically first files can display
            2,
            false,
            None,
            "hit".to_string(),
            caps,
        );

        let filler = "y".repeat(60);
        // Reverse alphabetical arrival (simulating parallel `rg` worker order).
        for name in ["z.rs", "m.rs", "b.rs", "a.rs"] {
            let line = format!("{name}\x001:hit {filler}");
            assert!(collector.feed_line(&line, false).is_continue());
        }

        assert_eq!(collector.total_matches, 4);
        assert_eq!(collector.total_files(), 4);
        assert_eq!(collector.by_file.len(), 2);

        let out = crate::core::user_env::with_vars(&[("RTK_RECALL", Some("0"))], || {
            collector.finish(true, false)
        });
        assert!(out.contains("a.rs:hit"), "expected a.rs in output:\n{out}");
        assert!(out.contains("b.rs:hit"), "expected b.rs in output:\n{out}");
        assert!(!out.contains("z.rs:hit"), "z.rs should be skipped:\n{out}");
        assert!(out.contains("+2 more files\n"), "{out}");
    }

    #[test]
    fn collector_handles_zero_max_results_without_panicking() {
        let mut collector = SearchCollector::new(
            80,
            0,
            25,
            false,
            None,
            "hit".to_string(),
            CollectorCaps::default(),
        );
        let line = "a.rs\x001:hit something long enough to trigger cap";
        assert!(collector.feed_line(line, false).is_continue());
        assert_eq!(collector.total_matches, 1);
        assert_eq!(collector.total_files(), 1);
        assert!(collector.by_file.is_empty());

        let out = crate::core::user_env::with_vars(&[("RTK_RECALL", Some("0"))], || {
            collector.finish(true, true)
        });
        assert!(out.contains("1 matches in 1 files:") || out.contains("hit"));
    }

    #[test]
    fn collector_breaks_immediately_on_first_unparsed_line() {
        let mut collector = SearchCollector::new(
            80,
            200,
            25,
            false,
            None,
            "hit".to_string(),
            CollectorCaps::default(),
        );
        assert!(collector.feed_line("a.rs\x001:hit", false).is_continue());
        assert!(
            collector
                .feed_line("Binary file blob.bin matches", false)
                .is_break()
        );
        assert!(collector.unparsed);
    }

    #[test]
    fn collector_handles_truncated_oversized_single_line() {
        let mut collector = SearchCollector::new(
            40,
            200,
            25,
            false,
            None,
            "NEEDLE".to_string(),
            CollectorCaps::default(),
        );
        let line = format!("bundle.min.js\x001:prefix NEEDLE {}", "z".repeat(200));
        assert!(collector.feed_line(&line, true).is_continue());
        assert!(collector.capture_capped);
        assert!(collector.plain_raw.is_none());

        let out = crate::core::user_env::with_vars(&[("RTK_RECALL", Some("0"))], || {
            collector.finish(true, true)
        });
        assert!(out.starts_with("1 matches in 1 files:\n\n"), "{out}");
        assert!(out.contains("bundle.min.js:1:"), "{out}");
        assert!(out.len() < 512, "output must stay compact:\n{out}");
    }

    #[test]
    fn collector_caps_stored_entries_at_raw_cap_even_with_huge_max_results() {
        let caps = CollectorCaps {
            raw_cap: 512,
            per_file_tee_cap: 128,
            total_per_file_tee_cap: 256,
            skipped_tee_cap: 128,
        };
        let mut collector =
            SearchCollector::new(80, 100_000, 100_000, false, None, "hit".to_string(), caps);
        for i in 1..=200 {
            let line = format!("f.rs\x00{i}:hit {}", "a".repeat(60));
            assert!(collector.feed_line(&line, false).is_continue());
        }
        assert!(collector.entries_capped);
        assert!(
            collector.stored_entry_bytes <= caps.raw_cap + 128,
            "stored_entry_bytes={} exceeded raw_cap={}",
            collector.stored_entry_bytes,
            caps.raw_cap
        );
        assert_eq!(collector.total_matches, 200);
        let bucket = collector.by_file.get("f.rs").expect("f.rs bucket");
        assert!(
            !bucket.overflow_tee.is_empty(),
            "matches past entries_capped must fall through into overflow_tee"
        );

        let tmp = tempfile::tempdir().expect("tempdir");
        let db = tmp.path().join("recall.db");
        let out = crate::core::user_env::with_vars(
            &[
                ("RTK_RECALL", None),
                ("RTK_TEE", None),
                ("RTK_RECALL_DB", Some(db.to_str().expect("utf8 db path"))),
            ],
            || collector.finish(true, true),
        );
        assert!(
            out.contains("rtk recall ") || out.contains("see remaining:"),
            "entries_capped overflow must emit a valid recovery hint:\n{out}"
        );
    }

    #[test]
    fn collector_exhausted_total_per_file_tee_cap_does_not_emit_banner_only_hint() {
        let caps = CollectorCaps {
            raw_cap: 16 * 1024,
            per_file_tee_cap: 256,
            total_per_file_tee_cap: 256,
            skipped_tee_cap: 256,
        };
        let mut collector = SearchCollector::new(
            80,
            20,
            2, // per_file
            false,
            None,
            "hit".to_string(),
            caps,
        );

        // File A fills the entire `total_per_file_tee_cap` (256 bytes).
        for i in 1..=20 {
            let line = format!("a.rs\x00{i}:hit {}", "x".repeat(40));
            assert!(collector.feed_line(&line, false).is_continue());
        }
        // File B has overflow entries past `per_file`, but zero `total_per_file_tee_cap` remains.
        for i in 1..=10 {
            let line = format!("b.rs\x00{i}:hit {}", "y".repeat(40));
            assert!(collector.feed_line(&line, false).is_continue());
        }

        let b_bucket = collector.by_file.get("b.rs").expect("b.rs bucket");
        assert!(b_bucket.overflow_tee.is_empty());
        assert!(b_bucket.overflow_tee_truncated);

        let tmp = tempfile::tempdir().expect("tempdir");
        let db = tmp.path().join("recall.db");
        let out = crate::core::user_env::with_vars(
            &[
                ("RTK_RECALL", None),
                ("RTK_TEE", None),
                ("RTK_RECALL_DB", Some(db.to_str().expect("utf8 db path"))),
            ],
            || collector.finish(true, true),
        );
        // File A has real buffered overflow -> gets a recovery hint.
        let a_more = out
            .lines()
            .find(|l| l.contains("+18 more in a.rs"))
            .expect("a.rs overflow line");
        assert!(
            a_more.contains("rtk recall ") || a_more.contains("see remaining:"),
            "a.rs should still have a recovery hint: {a_more}"
        );
        // File B has no buffered hidden lines -> must NOT emit a banner-only `[+1 hidden: ...]`.
        let b_more = out
            .lines()
            .find(|l| l.contains("+8 more in b.rs"))
            .expect("b.rs overflow line");
        assert_eq!(
            b_more, "  +8 more in b.rs",
            "exhausted tee budget must not emit a banner-only hint: {b_more}"
        );
    }

    #[test]
    fn append_capped_text_respects_multibyte_utf8_boundaries() {
        let mut dest = String::new();
        let mut truncated = false;
        let line1 = "line1: สวัสดี\n";
        let text = format!("{line1}line2: สวัสดี\n");
        // Cap right in the middle of a 3-byte UTF-8 char on line 2.
        let mid_line2 = line1.len() + "line2: ".len() + 1;
        assert!(!text.is_char_boundary(mid_line2));
        append_capped_text(&mut dest, &mut truncated, mid_line2, &text);
        assert!(truncated);
        assert_eq!(dest, line1);
    }

    #[test]
    fn bounded_stream_handles_both_engines_high_output_empty_and_non_utf8() {
        let dir = tempfile::tempdir().expect("tempdir");
        let many_path = dir.path().join("many.txt");
        let mut body = String::new();
        for i in 0..80 {
            let _ = writeln!(body, "NEEDLE_TEST row {i} {}", "w".repeat(80));
        }
        std::fs::write(&many_path, &body).expect("write many.txt");

        let bin_utf8_path = dir.path().join("mixed.txt");
        let mut mixed = b"NEEDLE_TEST valid\n".to_vec();
        mixed.extend_from_slice(b"NEEDLE_TEST bad_utf8 \xff\xfe end\n");
        std::fs::write(&bin_utf8_path, &mixed).expect("write mixed.txt");

        for engine in [Engine::Rg, Engine::Grep] {
            let available = resolved_command(engine.bin())
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if !available {
                continue;
            }

            // 1. High-output search with small caps exercises bounded streaming for both engines.
            let caps = CollectorCaps {
                raw_cap: 4096,
                per_file_tee_cap: 512,
                total_per_file_tee_cap: 1024,
                skipped_tee_cap: 512,
            };
            let mut collector =
                SearchCollector::new(80, 20, 5, false, None, "NEEDLE_TEST".to_string(), caps);
            let paths = vec![many_path.to_string_lossy().into_owned()];
            let patterns = vec!["NEEDLE_TEST".to_string()];
            let mut cmd = engine_command(engine, &[] as &[&str], &patterns, &paths, false);
            let res = exec_stream_lines_stdin(
                &mut cmd,
                SEARCH_STDERR_CAP,
                MAX_SEARCH_LINE_BYTES,
                |line, trunc| collector.feed_line(line, trunc),
            )
            .expect("stream search");

            assert_eq!(res.exit_code, 0, "engine={}", engine.label());
            assert!(res.stdout_bytes > 0);
            assert!(!collector.unparsed);
            assert_eq!(collector.total_matches, 80);
            assert!(collector.plain_raw.is_none());

            let out = crate::core::user_env::with_vars(&[("RTK_RECALL", Some("0"))], || {
                collector.finish(false, false)
            });
            assert!(
                out.starts_with("80 matches in 1 files:\n\n"),
                "engine={} out={out}",
                engine.label()
            );
            assert!(out.contains("  +75 more in"), "out={out}");

            // 2. Zero-match exits 1 with empty collector.
            let mut zero_collector = SearchCollector::new(
                80,
                20,
                5,
                false,
                None,
                "NO_SUCH_NEEDLE_XYZ".to_string(),
                CollectorCaps::default(),
            );
            let zero_patterns = vec!["NO_SUCH_NEEDLE_XYZ".to_string()];
            let mut zero_cmd =
                engine_command(engine, &[] as &[&str], &zero_patterns, &paths, false);
            let zero_res = exec_stream_lines_stdin(
                &mut zero_cmd,
                SEARCH_STDERR_CAP,
                MAX_SEARCH_LINE_BYTES,
                |line, trunc| zero_collector.feed_line(line, trunc),
            )
            .expect("zero search");
            assert_eq!(zero_res.exit_code, 1, "engine={}", engine.label());
            assert!(!zero_collector.has_non_whitespace);

            // 3. Non-UTF-8 bytes in a line do not abort or drop subsequent lines.
            let mut mixed_collector = SearchCollector::new(
                80,
                20,
                25,
                false,
                None,
                "NEEDLE_TEST".to_string(),
                CollectorCaps::default(),
            );
            let mixed_paths = vec![bin_utf8_path.to_string_lossy().into_owned()];
            let mut mixed_cmd = engine_command(engine, &["-a"], &patterns, &mixed_paths, false);
            let mixed_res = exec_stream_lines_stdin(
                &mut mixed_cmd,
                SEARCH_STDERR_CAP,
                MAX_SEARCH_LINE_BYTES,
                |line, trunc| mixed_collector.feed_line(line, trunc),
            )
            .expect("mixed utf8 search");
            assert_eq!(mixed_res.exit_code, 0, "engine={}", engine.label());
            assert_eq!(mixed_collector.total_matches, 2);
        }
    }
}
