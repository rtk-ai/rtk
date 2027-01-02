//! Filters Nix command output (nix build, nix develop, nix flake, nix-build, nix-shell, etc.).
//!
//! Nix commands produce extremely verbose output: download progress, hash prefixes,
//! store path copies, and evaluation traces. This filter compresses that noise while
//! preserving errors, warnings, and final build results.
//!
//! `nix search` has its own renderer: a broad search lists tens of thousands of
//! packages over two lines each, so one line per package is kept (the first
//! [`CAP_LIST`], the rest counted) instead of the generic filter. A search with
//! `--json`, `-v`/`--verbose`, `--debug`, `--debugger`, `--log-format` or
//! `--trace-function-calls` passes through untouched.
//!
//! When the invocation wraps another command (`nix develop -c cargo test`,
//! `nix-shell --run 'cargo test'`), this module detects the wrapped argv and
//! respawns through nix with a nested rtk so the inner command is filtered by
//! its own module while still executing inside the nix environment.

use crate::core::arg_tokenizer::{self, Dialect, Flag, Grammar, ValueSpec};
use crate::core::runner::{self, RunMode};
use crate::core::shell::display_args;
use crate::core::stream::RAW_CAP;
use crate::core::truncate::CAP_LIST;
use crate::core::utils::{resolved_command, strip_ansi};
use crate::discover::lexer::shell_split;
use crate::discover::registry::rewrite_command;
use anyhow::Result;
use regex::Regex;
use std::ffi::OsString;
use std::path::Path;
use std::sync::LazyLock;

/// `nix search` results shown before the rest are only counted.
const MAX_SEARCH_RESULTS: usize = CAP_LIST;
/// stdout this close to the runner's capture cap may have lost its tail, so
/// the result count is reported as a lower bound. A line longer than this (a
/// flake description over 64 KiB) skipped at the cap can still go unnoticed.
const CAPTURE_MARGIN: usize = 64 * 1024;

static STORE_PATH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/nix/store/[a-z0-9]{32}-").unwrap());

static PROGRESS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(copying path|copying file|downloading|fetching|unpacking|building derivation|querying|these \d+ paths|these derivations)").unwrap()
});

static TRACE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(trace|evaluating file|while evaluating|instantiated)").unwrap()
});

static PLAN_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(this derivation will be built|these \d+ derivations will be built|these \d+ paths will be fetched|these paths will be fetched|this path will be fetched)").unwrap()
});

static STORE_LIST_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s+/nix/store/").unwrap());

static WARNING_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(warning|warn):").unwrap());

static ERROR_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^error:").unwrap());

/// Run a `nix` subcommand with filtered output.
///
/// `nix search` gets the dedicated renderer below; every other subcommand
/// goes through the generic filter.
pub fn run(args: &[String], verbose: u8) -> Result<i32> {
    if nix_operation(args) != Some("search") {
        return run_tool("nix", args, verbose);
    }
    if passes_through(args) {
        let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
        return runner::run_passthrough("nix", &os_args, verbose);
    }
    run_search(args, verbose)
}

pub fn run_legacy(tool: &str, args: &[String], verbose: u8) -> Result<i32> {
    run_tool(tool, args, verbose)
}

fn run_tool(tool: &str, args: &[String], verbose: u8) -> Result<i32> {
    let args_display = display_args(args);

    // Wrapped-command delegation: respawn through nix with a nested rtk so
    // the inner command gets its own module's filter while still running
    // inside the nix environment. The outer layer streams passthrough; the
    // inner rtk does the real filtering and tracking.
    let nested = std::env::current_exe()
        .ok()
        .and_then(|exe| nested_spawn_argv(tool, args, &exe));
    if let Some(argv) = nested {
        let mut cmd = resolved_command(tool);
        for arg in &argv[1..] {
            cmd.arg(arg);
        }
        if verbose > 0 {
            eprintln!("Nested rtk: {} {}", tool, argv[1..].join(" "));
        }
        return runner::run(
            cmd,
            tool,
            &args_display,
            RunMode::Passthrough,
            runner::RunOptions::default(),
        );
    }

    let mut cmd = resolved_command(tool);

    for arg in args {
        cmd.arg(arg);
    }

    if verbose > 0 {
        eprintln!("Running: {} {}", tool, args_display);
    }

    runner::run_filtered(
        cmd,
        tool,
        &args_display,
        filter_nix_output,
        runner::RunOptions::default(),
    )
}

fn run_search(args: &[String], verbose: u8) -> Result<i32> {
    let mut cmd = resolved_command("nix");
    for arg in args {
        cmd.arg(arg);
    }

    let args_display = display_args(args);
    if verbose > 0 {
        eprintln!("Running: nix {}", args_display);
    }

    // stdin stays the agent's: `nix search -f - …` reads the expression there.
    runner::run_filtered_with_exit(
        cmd,
        "nix",
        &args_display,
        filter_nix_search,
        runner::RunOptions::stdout_only().inherit_stdin().tee("nix"),
    )
}

/// The nix subcommand, skipping global flags that take values.
///
/// Unknown flags are not assumed to take a value. Misreading one falls through
/// to the real command instead of filtering a build log.
fn nix_operation(args: &[String]) -> Option<&str> {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            return args.get(index + 1).map(String::as_str);
        }
        if let Some(name) = arg.strip_prefix("--") {
            let name = name.split('=').next().unwrap_or(name);
            index += 1;
            if !arg.contains('=') {
                index += flag_values(name).min(args.len().saturating_sub(index));
            }
            continue;
        }
        if arg.starts_with('-') && arg != "-" {
            index += 1;
            continue;
        }
        return Some(arg);
    }
    None
}

fn flag_values(name: &str) -> usize {
    match name {
        "option" => 2,
        "log-format" | "store" | "file" | "expr" | "include" => 1,
        _ => 0,
    }
}

/// `--flag=v` or `--flag v`.
const VALUE: ValueSpec = ValueSpec::value();

const DEBUG: Flag = Flag::long("debug");
const DEBUGGER: Flag = Flag::long("debugger");
const JSON: Flag = Flag::long("json");
const LOG_FORMAT: Flag = Flag::long("log-format").takes(VALUE);
const TRACE_FUNCTION_CALLS: Flag = Flag::long("trace-function-calls");
const VERBOSE: Flag = Flag::pair("v", "verbose");

/// The flags that make a search pass through, and the options `nix search
/// --help` lists that take a value. The ones taking two (`--arg`, `--option`,
/// …) are given their first only: the second reads as a positional, which
/// costs nothing unless it is one of these flags.
const SEARCH_FLAGS: &[Flag] = &[
    Flag::long("arg").takes(VALUE),
    Flag::long("arg-from-file").takes(VALUE),
    Flag::long("arg-from-stdin").takes(VALUE),
    Flag::long("argstr").takes(VALUE),
    DEBUG,
    DEBUGGER,
    Flag::long("eval-store").takes(VALUE),
    Flag::pair("e", "exclude").takes(VALUE),
    Flag::long("expr").takes(VALUE),
    Flag::pair("f", "file").takes(VALUE),
    Flag::pair("I", "include").takes(VALUE),
    Flag::long("inputs-from").takes(VALUE),
    JSON,
    LOG_FORMAT,
    Flag::long("option").takes(VALUE),
    Flag::long("output-lock-file").takes(VALUE),
    Flag::long("override-flake").takes(VALUE),
    Flag::long("override-input").takes(VALUE),
    Flag::long("reference-lock-file").takes(VALUE),
    TRACE_FUNCTION_CALLS,
    Flag::long("update-input").takes(VALUE),
    VERBOSE,
];

const SEARCH_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[SEARCH_FLAGS]);

/// Whether the search is left as nix prints it. `--json` is output for a
/// program; `--debugger` is interactive. `-v`, `--debug` and
/// `--log-format internal-json` print a record per attribute on stderr (14 to
/// 24 MB on nixpkgs), `--trace-function-calls` one per function
/// call: past the runner's 10 MiB capture, which skips lines once full, the
/// error nix prints last can be lost. Any `--log-format` is left alone. Read
/// from tokens, so that a flag's value (`-e --json`) or an argument past `--`
/// is not mistaken for them.
fn passes_through(args: &[String]) -> bool {
    arg_tokenizer::tokenize_grammar(args, &SEARCH_GRAMMAR)
        .iter()
        .any(|t| {
            t.is_one_of(&[
                DEBUG,
                DEBUGGER,
                JSON,
                LOG_FORMAT,
                TRACE_FUNCTION_CALLS,
                VERBOSE,
            ])
        })
}

fn filter_nix_search(stdout: &str, exit_code: i32) -> String {
    render_search(stdout, exit_code != 0, |entries, first_hidden| {
        crate::core::tee::force_tee_tail_hint(entries, "nix-search", first_hidden)
    })
}

/// Renders the stdout of `nix search`: per result, `* name (version)` at
/// column 0 and its description indented on the next line, with a blank line
/// before each later result.
/// `failed`: nix exited non-zero. `recovery` stores every entry line and
/// returns the hint that recalls the ones past the cap (1-based first hidden
/// line).
fn render_search(
    stdout: &str,
    failed: bool,
    recovery: impl Fn(&str, usize) -> Option<String>,
) -> String {
    let mut entries: Vec<String> = Vec::new();
    let mut pending: Option<String> = None;

    for raw_line in stdout.lines() {
        // nix colours its output even outside a terminal.
        let line = strip_ansi(raw_line);
        let trimmed = line.trim();
        if let Some(name) = line.strip_prefix("* ") {
            if let Some(entry) = pending.replace(normalize_entry_name(name)) {
                entries.push(entry);
            }
        } else if let Some(entry) = pending.take() {
            if line.starts_with(' ') {
                entries.push(if trimmed.is_empty() {
                    entry
                } else {
                    format!("{entry} - {}", trimmed.replace('\r', " "))
                });
            } else if trimmed.is_empty() {
                entries.push(entry);
            } else {
                // The rest of a name holding a newline: nix prints it as is.
                // (A segment that is empty, or starts with a space or `* `,
                // is misread; no nixpkgs name holds a newline at all.)
                pending = Some(format!("{entry} {}", trimmed.replace('\r', " ")));
            }
        }
        // Left: the blank line before a result, and an indented line with no
        // entry before it, a description whose entry the runner's capture
        // skipped at the cap (it keeps shorter lines after one that no longer
        // fits).
    }
    if let Some(entry) = pending {
        entries.push(entry);
    }

    if entries.is_empty() {
        // Nothing to compact: stdout as nix printed it.
        return stdout.to_string();
    }
    let total = entries.len();
    let shown = total.min(MAX_SEARCH_RESULTS);
    // The count is a floor when the runner's capture cap dropped the tail, and
    // when nix failed: it stops at the first evaluation error, after printing
    // the results found so far.
    let at_least = if failed || stdout.len() + CAPTURE_MARGIN >= RAW_CAP {
        "at least "
    } else {
        ""
    };
    let noun = if total == 1 { "result" } else { "results" };
    let mut out = vec![format!("Nix: {at_least}{total} {noun} (showing {shown})")];
    out.extend(entries.iter().take(shown).cloned());
    if total > shown {
        out.push(format!(
            "… {at_least}+{} more, refine the query",
            total - shown
        ));
        if let Some(hint) = recovery(&entries.join("\n"), MAX_SEARCH_RESULTS + 1) {
            out.push(hint);
        }
    }
    out.join("\n")
}

fn normalize_entry_name(entry: &str) -> String {
    let entry = entry.replace('\r', " ");
    if let Some(rest) = entry.strip_prefix("legacyPackages.")
        && let Some(dot_idx) = rest.find('.')
    {
        return rest[dot_idx + 1..].to_string();
    }
    entry
}

/// How the wrapper consumes its wrapped command.
#[derive(Debug, PartialEq, Eq)]
enum WrapForm {
    /// `nix … (-c|--command) <argv…>`: the wrapped command is a sequence of
    /// sibling argv tokens and nothing follows it.
    ArgvTail,
    /// Legacy `nix-shell (-c|--command|--run) '<string>' [more flags…]`: the
    /// wrapped command arrives as one shell-string argument and further nix
    /// flags may follow it.
    ShellString,
}

/// Location of the wrapped command inside a wrapper invocation.
#[derive(Debug, PartialEq, Eq)]
struct WrapPoint {
    /// Number of leading args kept verbatim, including the wrap marker itself.
    prefix_len: usize,
    /// Quote-resolved tokens of the wrapped command.
    wrapped: Vec<String>,
    /// How the wrapper consumes the wrapped command.
    form: WrapForm,
}

/// Find where a wrapped inner command starts within `args`, or `None` when
/// this invocation has no delegatable wrap point.
fn find_wrap_point(tool: &str, args: &[String]) -> Option<WrapPoint> {
    match tool {
        "nix" => find_nix_wrap_point(args),
        "nix-shell" => find_shell_wrap_point(args),
        // nix-build and nix-env never execute a delegated command.
        _ => None,
    }
}

/// Modern `nix` CLI. Only `-c`/`--command` introduces an executed command.
/// Post-`--` positionals are not one: `nix run` passes them to the flake's app
/// and `nix shell` parses them as additional installables, and `nix develop --
/// cmd` is rejected outright, so inserting rtk there would corrupt execution.
fn find_nix_wrap_point(args: &[String]) -> Option<WrapPoint> {
    if args.is_empty() {
        return None;
    }

    let markers: Vec<usize> = args[1..]
        .iter()
        .enumerate()
        .filter(|(_, arg)| arg.as_str() == "-c" || arg.as_str() == "--command")
        .map(|(i, _)| i + 1)
        .collect();

    if markers.len() > 1 {
        return None;
    }

    let idx = *markers.first()?;
    wrap_point_at(args, idx + 1, WrapForm::ArgvTail)
}

/// Legacy `nix-shell`, whose `-c|--command|--run` each consume ONE following
/// token holding a shell string.
fn find_shell_wrap_point(args: &[String]) -> Option<WrapPoint> {
    let markers: Vec<usize> = args
        .iter()
        .enumerate()
        .filter(|(_, arg)| matches!(arg.as_str(), "-c" | "--command" | "--run"))
        .map(|(i, _)| i)
        .collect();

    if markers.len() != 1 {
        return None;
    }

    let idx = markers[0];
    let raw = args.get(idx + 1)?;
    // Resolve quoting so the inner rewrite sees plain argv words.
    let wrapped = shell_split(raw);
    if wrapped.is_empty() {
        return None;
    }
    Some(WrapPoint {
        prefix_len: idx + 1,
        wrapped,
        form: WrapForm::ShellString,
    })
}

fn wrap_point_at(args: &[String], start: usize, form: WrapForm) -> Option<WrapPoint> {
    if start >= args.len() {
        return None;
    }
    let wrapped: Vec<String> = args[start..].to_vec();
    if wrapped.iter().any(String::is_empty) {
        return None;
    }
    Some(WrapPoint {
        prefix_len: start,
        wrapped,
        form,
    })
}

/// Build the nested `<exe> rtk <wrapped…>` argv, or `None` when the wrapped
/// command cannot be safely delegated.
///
/// Acceptance is deliberately narrow: the rewrite must be a pure `"rtk "`
/// prefix insertion over the whitespace-joined tokens, and re-splitting the
/// rewritten line must reproduce exactly the original tokens plus the
/// inserted `rtk`. Anything else (compound commands, unknown tools, output-
/// tool specials, arguments whose spaces would not survive the round trip)
/// falls back to the generic nix filter.
fn nested_rtk_argv(wrapped_tokens: &[String], exe: &Path) -> Option<Vec<String>> {
    let joined = wrapped_tokens.join(" ");

    // Single commands only. Compound strings would nest rtk around at most
    // one segment, leaving the others unfiltered, so they stay generic.
    if joined.contains("&&")
        || joined.contains("||")
        || joined.contains(';')
        || joined.contains('|')
        || joined.contains(" & ")
    {
        return None;
    }

    let rewritten = rewrite_command(&joined, &[], &[])?;
    if rewritten.strip_prefix("rtk ") != Some(joined.as_str()) {
        return None;
    }

    // Corruption guard: surviving cases have whitespace-free tokens, which
    // also makes the legacy shell-string re-join lossless.
    let mut tokens = shell_split(&rewritten);
    if tokens.len() != wrapped_tokens.len() + 1 || tokens[0] != "rtk" {
        return None;
    }
    tokens[0] = exe.display().to_string();
    Some(tokens)
}

/// Full child argv spawning `tool` around a nested rtk, or `None` when the
/// invocation cannot be delegated and must keep the generic filter.
fn nested_spawn_argv(tool: &str, args: &[String], exe: &Path) -> Option<Vec<String>> {
    let wp = find_wrap_point(tool, args)?;
    let mut inner = nested_rtk_argv(&wp.wrapped, exe)?;
    let exe_arg = inner.remove(0);

    let mut argv: Vec<String> = Vec::with_capacity(wp.prefix_len + inner.len() + 2);
    argv.push(tool.to_string());
    argv.extend(args[..wp.prefix_len].iter().cloned());

    match wp.form {
        WrapForm::ArgvTail => {
            // nix hands each token straight to execvp: no shell, no quoting.
            argv.push(exe_arg);
            argv.extend(inner);
        }
        WrapForm::ShellString => {
            // nix-shell hands the whole command to `bash -c`, so the nested
            // argv goes back into a single string.
            if exe_arg.chars().any(char::is_whitespace) {
                return None;
            }
            let mut joined = exe_arg;
            for tok in inner {
                joined.push(' ');
                joined.push_str(&tok);
            }
            argv.push(joined);
            argv.extend(args[wp.prefix_len + 1..].iter().cloned());
        }
    }

    Some(argv)
}

/// Filter nix output: strip download noise, compress store paths, keep errors/warnings/results.
fn filter_nix_output(output: &str) -> String {
    if output.trim().is_empty() {
        return String::new();
    }

    let mut result_lines: Vec<String> = Vec::new();
    let mut counters = Counters::new();

    for line in output.lines() {
        let trimmed = line.trim();

        if trimmed.is_empty() {
            continue;
        }

        if ERROR_RE.is_match(trimmed) {
            counters.flush(&mut result_lines);
            result_lines.push(compress_store_paths(trimmed));
            continue;
        }

        if WARNING_RE.is_match(trimmed) {
            counters.flush(&mut result_lines);
            result_lines.push(compress_store_paths(trimmed));
            continue;
        }

        if PLAN_HEADER_RE.is_match(trimmed) {
            counters.flush(&mut result_lines);
            result_lines.push(trimmed.to_string());
            counters.in_store_list = true;
            continue;
        }

        if STORE_LIST_RE.is_match(line) && counters.in_store_list {
            counters.store_list += 1;
            continue;
        }

        if counters.in_store_list && !STORE_LIST_RE.is_match(line) {
            counters.flush(&mut result_lines);
        }

        if trimmed.starts_with("copying path") || trimmed.starts_with("copying file") {
            counters.copies += 1;
            continue;
        }

        if trimmed.starts_with("downloading '") || trimmed.starts_with("fetching ") {
            counters.downloads += 1;
            continue;
        }

        if TRACE_RE.is_match(trimmed) {
            continue;
        }

        if PROGRESS_RE.is_match(trimmed) {
            continue;
        }

        let compressed = compress_store_paths(trimmed);
        result_lines.push(compressed);
    }

    counters.flush(&mut result_lines);

    if result_lines.len() > 50 {
        let head: Vec<String> = result_lines[..25].to_vec();
        let tail: Vec<String> = result_lines[result_lines.len() - 20..].to_vec();
        let skipped = result_lines.len() - 45;
        let mut truncated = head;
        truncated.push(format!("... ({} lines omitted)", skipped));
        truncated.extend(tail);
        result_lines = truncated;
    }

    result_lines.join("\n")
}

/// Accumulated progress counters, flushed into summary lines when interrupted.
struct Counters {
    downloads: usize,
    copies: usize,
    store_list: usize,
    in_store_list: bool,
}

impl Counters {
    fn new() -> Self {
        Self {
            downloads: 0,
            copies: 0,
            store_list: 0,
            in_store_list: false,
        }
    }

    fn flush(&mut self, lines: &mut Vec<String>) {
        if self.store_list > 0 {
            lines.push(format!("  ({} paths)", self.store_list));
            self.store_list = 0;
        }
        self.in_store_list = false;

        if self.downloads > 0 {
            lines.push(format!("[downloaded {}]", self.downloads));
            self.downloads = 0;
        }
        if self.copies > 0 {
            lines.push(format!("[copied {}]", self.copies));
            self.copies = 0;
        }
    }
}

/// Shorten /nix/store/<32-char-hash>-name to /nix/store/<7-char>…-name
fn compress_store_paths(line: &str) -> String {
    STORE_PATH_RE
        .replace_all(line, |caps: &regex::Captures<'_>| {
            let matched = caps.get(0).map(|m| m.as_str()).unwrap_or("");
            // /nix/store/ = 11 chars, hash = 32 chars, then -
            if matched.len() >= 18 {
                format!("/nix/store/{}...-", &matched[11..18])
            } else {
                matched.to_string()
            }
        })
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::arg_tokenizer::TokenKind;

    fn count_tokens(text: &str) -> usize {
        text.split_whitespace().count()
    }

    #[test]
    fn test_filter_empty() {
        assert_eq!(filter_nix_output(""), "");
        assert_eq!(filter_nix_output("   "), "");
    }

    #[test]
    fn test_filter_preserves_errors() {
        let input = "error: attribute 'foo' not found\nsome noise\n";
        let output = filter_nix_output(input);
        assert!(output.contains("error: attribute 'foo' not found"));
    }

    #[test]
    fn test_filter_preserves_warnings() {
        let input = "warning: Git tree is dirty\ncopying path /nix/store/abc123\n";
        let output = filter_nix_output(input);
        assert!(output.contains("warning: Git tree is dirty"));
    }

    #[test]
    fn test_filter_compresses_downloads() {
        let input = "\
downloading 'https://cache.nixos.org/nar/abc.nar.xz'
downloading 'https://cache.nixos.org/nar/def.nar.xz'
downloading 'https://cache.nixos.org/nar/ghi.nar.xz'
error: build failed";
        let output = filter_nix_output(input);
        assert!(output.contains("[downloaded 3]"));
        assert!(output.contains("error: build failed"));
        assert!(!output.contains("cache.nixos.org"));
    }

    #[test]
    fn test_filter_compresses_copies() {
        let input = "\
copying path '/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1-foo' from 'https://cache.nixos.org'
copying path '/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa2-bar' from 'https://cache.nixos.org'
copying path '/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa3-baz' from 'https://cache.nixos.org'";
        let output = filter_nix_output(input);
        assert!(output.contains("[copied 3]"));
        assert!(!output.contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
    }

    #[test]
    fn test_filter_compresses_store_paths_inline() {
        let line = "building /nix/store/abcdefghijklmnopqrstuvwxyz012345-hello-2.12.1.drv";
        let output = compress_store_paths(line);
        assert!(output.contains("/nix/store/abcdefg...-"));
        assert!(output.contains("hello-2.12.1.drv"));
    }

    #[test]
    fn test_filter_store_list() {
        let input = "\
these 5 derivations will be built:
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1-foo.drv
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa2-bar.drv
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa3-baz.drv
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa4-qux.drv
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa5-quux.drv
building derivation foo";
        let output = filter_nix_output(input);
        assert!(output.contains("these 5 derivations will be built:"));
        assert!(output.contains("(5 paths)"));
        assert!(!output.contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
    }

    #[test]
    fn test_filter_fetch_plan_list() {
        // Real nix fetch plans carry size annotations; the header must be kept
        // and its store paths counted instead of dropped by progress filtering.
        let input = "\
these 3 paths will be fetched (12.40 MiB download, 31.55 MiB unpacked):
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1-python3-3.12.4
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa2-setuptools
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa3-pip";
        let output = filter_nix_output(input);
        assert!(output.contains("these 3 paths will be fetched"));
        assert!(output.contains("(3 paths)"));
        assert!(!output.contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
    }

    #[test]
    fn test_error_lines_get_hash_compressed() {
        let input = "error: builder for '/nix/store/abcdefghijklmnopqrstuvwxyz012345-hello-2.12.1.drv' failed with exit code 1";
        let output = filter_nix_output(input);
        assert!(output.contains("error: builder for '/nix/store/abcdefg...-hello-2.12.1.drv'"));
        assert!(!output.contains("abcdefghijklmnopqrstuvwxyz012345"));
    }

    #[test]
    fn test_warning_lines_get_hash_compressed() {
        let input = "warning: cannot talk to '/nix/store/abcdefghijklmnopqrstuvwxyz012345-bad': No such file";
        let output = filter_nix_output(input);
        assert!(output.contains("/nix/store/abcdefg...-bad"));
        assert!(!output.contains("abcdefghijklmnopqrstuvwxyz012345"));
    }

    #[test]
    fn test_severity_matching_is_case_insensitive() {
        let input = "Error: attribute 'foo' missing\nWARNING: disk nearly full\n";
        let output = filter_nix_output(input);
        assert!(output.contains("Error: attribute 'foo' missing"));
        assert!(output.contains("WARNING: disk nearly full"));
    }

    #[test]
    fn test_flush_order_downloads_before_copies() {
        let input = "\
downloading 'https://cache.nixos.org/nar/a.nar.xz'
copying path '/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1-x' from 'https://cache.nixos.org'
error: build failed";
        let output = filter_nix_output(input);
        let dl = output.find("[downloaded 1]").expect("download summary");
        let cp = output.find("[copied 1]").expect("copy summary");
        let err = output.find("error: build failed").expect("error line");
        assert!(
            dl < cp && cp < err,
            "expected downloads, copies, then error; got:\n{output}"
        );
    }

    #[test]
    fn test_no_truncation_at_threshold() {
        // Exactly 50 surviving lines must pass through untruncated.
        let mut input = String::new();
        for i in 0..50 {
            input.push_str(&format!("building /nix/store/{i:032}-pkg-{i}.drv\n"));
        }
        let output = filter_nix_output(&input);
        assert_eq!(output.lines().count(), 50);
        assert!(!output.contains("lines omitted"));
    }

    #[test]
    fn test_truncates_very_long_output() {
        // 60 surviving lines -> 25 head + omission marker + 20 tail.
        let mut input = String::new();
        for i in 0..60 {
            input.push_str(&format!("building /nix/store/{i:032}-pkg-{i}.drv\n"));
        }
        let output = filter_nix_output(&input);
        let out_lines: Vec<&str> = output.lines().collect();
        assert_eq!(out_lines.len(), 46);
        assert_eq!(out_lines[25], "... (15 lines omitted)");
        assert!(output.ends_with("pkg-59.drv"), "tail must keep final line");
    }

    #[test]
    fn test_token_savings() {
        // Representative failed `nix build` log: eval traces, build plan, fetch plan,
        // cache transfer progress with size annotations, warning, and error tail.
        let input = "\
evaluating file '/home/user/proj/flake.nix'
trace: Flattening flake input 'nixpkgs'
trace: checking outdated outputs
these 10 derivations will be built:
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1-dep-a.drv
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa2-dep-b.drv
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa3-dep-c.drv
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa4-dep-d.drv
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa5-dep-e.drv
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa6-dep-f.drv
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa7-dep-g.drv
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa8-dep-h.drv
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa9-dep-i.drv
  /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa10-dep-j.drv
these 4 paths will be fetched (12.40 MiB download, 31.55 MiB unpacked):
  /nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb1-python3-3.12.4
  /nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb2-setuptools
  /nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb3-pip
  /nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb4-wheel
copying path '/nix/store/ccccccccccccccccccccccccccccccc1-foo' from 'https://cache.nixos.org'
copying path '/nix/store/ccccccccccccccccccccccccccccccc2-bar' from 'https://cache.nixos.org'
copying path '/nix/store/ccccccccccccccccccccccccccccccc3-baz' from 'https://cache.nixos.org'
copying path '/nix/store/ccccccccccccccccccccccccccccccc4-qux' from 'https://cache.nixos.org'
copying path '/nix/store/ccccccccccccccccccccccccccccccc5-quux' from 'https://cache.nixos.org'
downloading 'https://cache.nixos.org/nar/abc.nar.xz'... 8.50 MiB / 24.30 MiB
downloading 'https://cache.nixos.org/nar/def.nar.xz'... 3.10 MiB / 9.80 MiB
downloading 'https://cache.nixos.org/nar/ghi.nar.xz'... 0.40 MiB / 1.20 MiB
downloading 'https://cache.nixos.org/nar/jkl.nar.xz'... 5.20 MiB / 11.70 MiB
unpacking 'https://cache.nixos.org/nar/jkl.nar.xz'...
building '/nix/store/dddddddddddddddddddddddddddddddd1-hello-2.12.1.drv'...
warning: Git tree is dirty
error: builder for '/nix/store/dddddddddddddddddddddddddddddddd1-hello-2.12.1.drv^out' failed with exit code 1;
       make: *** [Makefile:42: hello.o] Error 1";

        let output = filter_nix_output(input);
        let input_tokens = count_tokens(input);
        let output_tokens = count_tokens(&output);

        let savings = 100.0 - (output_tokens as f64 / input_tokens as f64 * 100.0);
        assert!(
            savings >= 60.0,
            "Nix filter: expected >=60% savings, got {:.1}% (in={}, out={})",
            savings,
            input_tokens,
            output_tokens
        );
    }

    #[test]
    fn test_filter_skips_traces() {
        let input = "\
trace: value is 42
evaluating file '/nix/store/abc-source/default.nix'
while evaluating the attribute 'buildInputs'
error: something broke";
        let output = filter_nix_output(input);
        assert!(!output.contains("trace:"));
        assert!(!output.contains("evaluating file"));
        assert!(output.contains("error: something broke"));
    }

    // Search fixtures are real nix stdout captures.

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    /// `tests.*` attributes are results like any other: shown and counted.
    #[test]
    fn test_attributes_are_shown_and_counted() {
        let raw = include_str!("../../../tests/fixtures/nix/search_hello_stdout.txt");
        assert_eq!(
            filter_nix_search(raw, 0),
            "Nix: 6 results (showing 6)\n\
             haskellPackages.hello (1.0.0.2) - Hello World, an example package\n\
             hello (2.12.3) - Program that produces a familiar, friendly greeting\n\
             tests.arrayUtilities.getRunpathEntries.hello\n\
             tests.config.allowPkgsInPermittedInsecurePackages (2.12.3) - Program that produces a familiar, friendly greeting\n\
             tests.haskell.cabalSdist.helloFromCabalSdist (1.0.0.2) - Hello World, an example package\n\
             vdrPlugins.hello (2.8.4)"
        );
    }

    /// A search whose only match is a test attribute keeps the name with its
    /// description.
    #[test]
    fn only_match_under_tests_keeps_its_name() {
        let raw = include_str!("../../../tests/fixtures/nix/search_only_tests_stdout.txt");
        assert_eq!(
            filter_nix_search(raw, 0),
            "Nix: 1 result (showing 1)\ntests.gamma-test (3.0) - gamma only a test"
        );
    }

    /// Descriptions are read by position, whatever they start with.
    #[test]
    fn descriptions_shaped_like_entries_or_diagnostics_stay_descriptions() {
        let raw = include_str!("../../../tests/fixtures/nix/search_desc_shapes_stdout.txt");
        assert_eq!(
            filter_nix_search(raw, 0),
            "Nix: 10 results (showing 10)\n\
             packages.x86_64-linux.errlike (1.0) - error: looks like an error\n\
             packages.x86_64-linux.evallike (1.0) - evaluating 'something'\n\
             packages.x86_64-linux.last (9.9)\n\
             packages.x86_64-linux.locish (1.0) - at default.nix:3: odd\n\
             packages.x86_64-linux.nodesc (1.0)\n\
             packages.x86_64-linux.noversion (0) - has no version\n\
             packages.x86_64-linux.padded (1.0) - padded description\n\
             packages.x86_64-linux.starred (1.0) - * starred description\n\
             packages.x86_64-linux.unicode (1.0) - Ünïcödé — 日本語 description\n\
             packages.x86_64-linux.warnlike (1.0) - warning: looks like a warning"
        );
    }

    /// A description holding a `\r` (text read from a CRLF file) shows it as
    /// a space; a whitespace-only one gives a bare entry.
    #[test]
    fn carriage_return_and_blank_descriptions() {
        let raw =
            include_str!("../../../tests/fixtures/nix/search_cr_and_blank_descriptions_stdout.txt");
        assert_eq!(
            filter_nix_search(raw, 0),
            "Nix: 3 results (showing 3)\n\
             packages.x86_64-linux.a-cr (1) - first part second part\n\
             packages.x86_64-linux.b-ws (1)\n\
             packages.x86_64-linux.c-plain (1) - plain"
        );
    }

    /// Attribute names holding a newline or a `\r`, which nix prints as is.
    #[test]
    fn newline_and_carriage_return_in_names() {
        let raw =
            include_str!("../../../tests/fixtures/nix/search_newline_and_cr_names_stdout.txt");
        assert_eq!(
            filter_nix_search(raw, 0),
            "Nix: 3 results (showing 3)\n\
             packages.x86_64-linux.a b (1) - newline attr\n\
             packages.x86_64-linux.c d (1) - cr attr\n\
             packages.x86_64-linux.zz (1) - after"
        );
    }

    /// `CLICOLOR_FORCE=1` colours names and matches: nothing shown changes.
    #[test]
    fn colour_codes_are_ignored() {
        let colour = include_str!("../../../tests/fixtures/nix/search_jq_color_stdout.txt");
        let plain = include_str!("../../../tests/fixtures/nix/search_jq_stdout.txt");
        assert!(colour.contains('\x1b'));
        assert_eq!(
            render_search(colour, false, |_, _| None),
            render_search(plain, false, |_, _| None)
        );
    }

    /// nix colours its stdout even outside a terminal.
    #[test]
    fn coloured_stdout_outside_a_terminal() {
        let raw = include_str!("../../../tests/fixtures/nix/search_nix235_ripgrep_stdout.txt");
        let filtered = filter_nix_search(raw, 0);
        assert!(
            filtered.starts_with("Nix: 9 results (showing 9)\nbat-extras.batgrep ("),
            "{filtered}"
        );
        assert_eq!(filtered.lines().count(), 10, "{filtered}");
        assert!(!filtered.contains('\x1b'));
    }

    /// Past the cap: the count of the rest, then the hint that recalls exactly
    /// the hidden entry lines, as displayed.
    #[test]
    fn truncated_search_counts_the_rest_and_can_recall_it() {
        let raw = include_str!("../../../tests/fixtures/nix/search_jq_stdout.txt");
        let stored = std::cell::RefCell::new(None);
        let filtered = render_search(raw, false, |entries, first_hidden| {
            *stored.borrow_mut() = Some((entries.to_string(), first_hidden));
            Some("[recall hint]".to_string())
        });
        let lines: Vec<&str> = filtered.lines().collect();
        assert_eq!(lines[0], "Nix: 24 results (showing 20)");
        assert_eq!(lines[1], "fq (0.18.0) - jq for binary formats");
        assert_eq!(lines.len(), 23, "{filtered}");
        assert_eq!(lines[21], "… +4 more, refine the query");
        assert_eq!(lines[22], "[recall hint]");

        let (entries, first_hidden) = stored.into_inner().expect("recovery called");
        assert_eq!(first_hidden, 21);
        let stored_lines: Vec<&str> = entries.lines().collect();
        assert_eq!(stored_lines.len(), 24);
        assert_eq!(stored_lines[..20], lines[1..21]);
        assert_eq!(
            stored_lines[23],
            "python314Packages.xstatic-jquery-ui (1.13.0.2) - jquery-ui packaged static files for python"
        );
    }

    #[test]
    fn untruncated_search_has_no_more_hint() {
        let raw = include_str!("../../../tests/fixtures/nix/search_ripgrep_stdout.txt");
        let filtered = render_search(raw, false, |_, _| panic!("nothing to recall"));
        let lines: Vec<&str> = filtered.lines().collect();
        assert_eq!(lines[0], "Nix: 9 results (showing 9)");
        assert_eq!(lines.len(), 10, "{filtered}");
        assert!(lines.contains(&"vimPlugins.blink-ripgrep-nvim (2.2.7)"));
    }

    /// nix prints no blank line after the last result.
    #[test]
    fn last_entry_without_description_is_kept() {
        let raw = include_str!("../../../tests/fixtures/nix/search_nodesc_last_stdout.txt");
        assert_eq!(
            filter_nix_search(raw, 0),
            "Nix: 1 result (showing 1)\nvimPlugins.blink-ripgrep-nvim (2.2.7)"
        );
    }

    #[test]
    fn empty_stdout_shows_nothing() {
        assert_eq!(filter_nix_search("", 0), "");
    }

    /// nix stops at the first evaluation error after printing the results
    /// found so far (here one, then the throw), so a failed search's count is
    /// a floor.
    #[test]
    fn failed_search_count_is_a_floor() {
        let raw = include_str!("../../../tests/fixtures/nix/search_warn_then_throw_stdout.txt");
        assert_eq!(
            filter_nix_search(raw, 1),
            "Nix: at least 1 result (showing 1)\npackages.x86_64-linux.a-warned (1) - warned"
        );
        assert!(filter_nix_search(raw, 0).starts_with("Nix: 1 result "));
    }

    /// The capture the runner hands over when stdout passes the cap: it skips
    /// each line that no longer fits and keeps shorter ones after it
    /// (src/core/stream.rs, CaptureOnly).
    #[test]
    fn count_is_a_lower_bound_at_the_capture_cap() {
        let colour = include_str!("../../../tests/fixtures/nix/search_jq_color_stdout.txt");
        let stdout: Vec<&str> = colour.lines().collect();
        // The cut from real lines: entry E1 still fits but its long
        // description D1 does not, the blank after it does, the next entry E2
        // does not, its short description D2 does and arrives with no entry
        // before it. Whole lines up to a few KiB short of the cap, then the
        // blank lines the runner keeps while it skips longer ones, leave
        // exactly the room this cut needs.
        let pairs: Vec<(&str, &str)> = stdout
            .windows(2)
            .filter(|w| strip_ansi(w[0]).starts_with("* ") && strip_ansi(w[1]).starts_with("  "))
            .map(|w| (w[0], w[1]))
            .collect();
        let (e1, d1) = *pairs.iter().max_by_key(|(_, d)| d.len()).expect("pair");
        let (e2, d2) = *pairs
            .iter()
            .filter(|(e, d)| e.len() > d.len() + 1)
            .min_by_key(|(_, d)| d.len())
            .expect("pair");
        assert!(d1.len() >= d2.len() + 2);
        let mut capped = String::new();
        'fill: loop {
            for line in &stdout {
                if capped.len() + line.len() + 1 + 4096 > RAW_CAP {
                    break 'fill;
                }
                capped.push_str(line);
                capped.push('\n');
            }
        }
        capped.push('\n');
        while RAW_CAP - capped.len() > e1.len() + 1 + d2.len() + 2 {
            capped.push('\n');
        }
        for line in [e1, d1, "", e2, d2, ""] {
            if capped.len() + line.len() < RAW_CAP {
                capped.push_str(line);
                capped.push('\n');
            }
        }
        assert!(capped.ends_with(&format!("\n{e1}\n\n{d2}\n")), "the cut");
        let stored = std::cell::RefCell::new(String::new());
        let filtered = render_search(&capped, false, |entries, _| {
            *stored.borrow_mut() = entries.to_string();
            None
        });
        let lines: Vec<&str> = filtered.lines().collect();
        let total = capped
            .lines()
            .filter(|l| strip_ansi(l).starts_with("* "))
            .count();
        assert_eq!(
            lines[0],
            format!("Nix: at least {total} results (showing 20)")
        );
        assert_eq!(
            lines[21],
            format!("… at least +{} more, refine the query", total - 20)
        );
        assert_eq!(lines.len(), 22, "the orphan description is not shown");
        // E1 lost its description and D2 its entry: D2 belongs to nothing.
        let e1_name = normalize_entry_name(strip_ansi(e1).strip_prefix("* ").expect("entry"));
        assert_eq!(stored.borrow().lines().last(), Some(e1_name.as_str()));

        // A long line skipped at the cut leaves stdout short of the cap:
        // ripwire's 256-byte description, the longest in the ripgrep capture.
        // Its entry fits, it does not, the blank after it does, and stdout
        // ends 255 bytes short of the cap: still a floor. (This pins the
        // margin from below, at 256 bytes, not its 64 KiB.)
        let ripgrep = include_str!("../../../tests/fixtures/nix/search_ripgrep_stdout.txt");
        let lines_rg: Vec<&str> = ripgrep.lines().collect();
        let long = lines_rg
            .iter()
            .position(|l| l.len() > 250)
            .expect("long line");
        let (entry, description) = (lines_rg[long - 1], lines_rg[long]);
        let mut short = String::new();
        'fill: loop {
            for line in &lines_rg {
                if short.len() + line.len() + 1 + 4096 > RAW_CAP {
                    break 'fill;
                }
                short.push_str(line);
                short.push('\n');
            }
        }
        short.push('\n');
        while RAW_CAP - short.len() > entry.len() + 1 + description.len() {
            short.push('\n');
        }
        for line in [entry, description, ""] {
            if short.len() + line.len() < RAW_CAP {
                short.push_str(line);
                short.push('\n');
            }
        }
        assert_eq!(RAW_CAP - short.len(), description.len() - 1);
        assert!(render_search(&short, false, |_, _| None).starts_with("Nix: at least "));

        let block = include_str!("../../../tests/fixtures/nix/search_jq_stdout.txt");
        assert!(render_search(block, false, |_, _| None).starts_with("Nix: 24 results"));
    }

    /// Every result is either shown or counted, for every captured stdout. The
    /// expected count comes from the same search run with `--json` on the nix
    /// that printed the fixture, not from the parser under test; a fixture
    /// added without its count fails here.
    #[test]
    fn every_printed_result_is_shown_or_counted() {
        const JSON_COUNTS: &[(&str, usize)] = &[
            ("search_cr_and_blank_descriptions_stdout.txt", 3),
            ("search_desc_shapes_stdout.txt", 10),
            ("search_dirty_flake_stdout.txt", 2),
            ("search_hello_stdout.txt", 6),
            ("search_jq_broad_stdout.txt", 64),
            ("search_jq_color_stdout.txt", 24),
            ("search_jq_stdout.txt", 24),
            ("search_newline_and_cr_names_stdout.txt", 3),
            ("search_nix235_ripgrep_stdout.txt", 9),
            ("search_nodesc_last_stdout.txt", 1),
            ("search_only_tests_stdout.txt", 1),
            ("search_ripgrep_stdout.txt", 9),
            // `--json` fails on this flake: counted from its stdout capture.
            ("search_warn_then_throw_stdout.txt", 1),
        ];
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/nix");
        let mut checked = 0;
        for entry in std::fs::read_dir(&dir).expect("fixture dir") {
            let path = entry.expect("dir entry").path();
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if !(name.starts_with("search_") && name.ends_with("_stdout.txt")) {
                continue;
            }
            let raw = std::fs::read_to_string(&path).expect("read fixture");
            let printed = JSON_COUNTS
                .iter()
                .find(|(fixture, _)| *fixture == name)
                .map(|(_, count)| *count)
                .unwrap_or_else(|| panic!("{name}: add its `nix search --json` count"));
            let filtered = render_search(&raw, false, |_, _| None);
            checked += 1;
            let noun = if printed == 1 { "result" } else { "results" };
            assert!(
                filtered.starts_with(&format!("Nix: {printed} {noun} ")),
                "{name}: header\n{filtered}"
            );
            let shown = filtered
                .lines()
                .skip(1)
                .take_while(|l| !l.starts_with('…'))
                .count();
            let hidden: usize = filtered
                .lines()
                .find_map(|l| l.strip_prefix("… +")?.split(' ').next()?.parse().ok())
                .unwrap_or(0);
            assert_eq!(shown + hidden, printed, "{name}:\n{filtered}");
        }
        assert_eq!(checked, JSON_COUNTS.len(), "a listed fixture is missing");
    }

    /// Savings on a broad search (`nix search nixpkgs jq`, 64 results). Narrow
    /// ones gain little or nothing: there the runner prints nix's own output
    /// when the summary would not be smaller.
    #[test]
    fn broad_search_meets_the_savings_floor() {
        let raw = include_str!("../../../tests/fixtures/nix/search_jq_broad_stdout.txt");
        let filtered = render_search(raw, false, |_, _| None);
        let savings = 100.0 - count_tokens(&filtered) as f64 / count_tokens(raw) as f64 * 100.0;
        assert!(savings >= 20.0, "expected >=20% savings, got {savings:.1}%");
    }

    #[test]
    fn pass_through_flags_are_read_from_tokens() {
        for words in [
            &["--debug", "search", "nixpkgs", "jq"][..],
            &["--log-format", "raw", "search", "nixpkgs", "jq"],
            &["--offline", "search", "--json", "nixpkgs", "jq"],
            &["--trace-function-calls", "search", "nixpkgs", "jq"],
            &["--verbose", "search", "nixpkgs", "jq"],
            &["-v", "search", "nixpkgs", "jq"],
            &["-vv", "search", "nixpkgs", "jq"],
            &["search", "--debugger", "nixpkgs", "jq"],
            &["search", "-Lv", "nixpkgs", "jq"],
            &["search", "nixpkgs", "jq", "--json"],
            &["search", "nixpkgs", "jq", "--log-format=internal-json"],
            &["search", "nixpkgs", "jq", "--trace-function-calls"],
        ] {
            assert!(passes_through(&args(words)), "{words:?}");
        }
        for words in [
            &["-L", "search", "nixpkgs", "jq"][..],
            &["search", "--exclude", "--json", "nixpkgs"],
            &["search", "--no-trace-function-calls", "nixpkgs", "jq"],
            &["search", "-e", "--json", "nixpkgs", "jq"],
            &["search", "-e", "-v", "nixpkgs", "jq"],
            &["search", "nixpkgs", "--", "--json"],
            &["search", "nixpkgs", "jsonnet"],
        ] {
            assert!(!passes_through(&args(words)), "{words:?}");
        }
    }

    #[test]
    fn search_grammar_matches_its_table() {
        arg_tokenizer::assert_takes_value_table(
            &SEARCH_GRAMMAR,
            &[
                (
                    TokenKind::Long,
                    &[
                        "arg",
                        "arg-from-file",
                        "arg-from-stdin",
                        "argstr",
                        "eval-store",
                        "exclude",
                        "expr",
                        "file",
                        "include",
                        "inputs-from",
                        "log-format",
                        "option",
                        "output-lock-file",
                        "override-flake",
                        "override-input",
                        "reference-lock-file",
                        "update-input",
                    ],
                    Some(ValueSpec::value()),
                ),
                (
                    TokenKind::Long,
                    &[
                        "debug",
                        "debugger",
                        "json",
                        "trace-function-calls",
                        "verbose",
                    ],
                    None,
                ),
                (TokenKind::Short, &["e", "f", "I"], Some(ValueSpec::value())),
                (TokenKind::Short, &["v"], None),
            ],
        );
    }

    #[test]
    fn nix_operation_skips_global_flags() {
        assert_eq!(
            nix_operation(&["search".into(), "nixpkgs".into(), "hello".into()]),
            Some("search")
        );
        assert_eq!(
            nix_operation(&[
                "--offline".into(),
                "search".into(),
                "nixpkgs".into(),
                "ripgrep".into()
            ]),
            Some("search")
        );
        assert_eq!(
            nix_operation(&[
                "--log-format".into(),
                "bar".into(),
                "search".into(),
                "nixpkgs".into(),
                "hello".into()
            ]),
            Some("search")
        );
        assert_eq!(
            nix_operation(&["build".into(), "nixpkgs#hello".into()]),
            Some("build")
        );
        assert_eq!(
            nix_operation(&[
                "shell".into(),
                "nixpkgs#cargo".into(),
                "-c".into(),
                "cargo".into(),
                "build".into()
            ]),
            Some("shell")
        );
        assert_eq!(
            nix_operation(&[
                "--option".into(),
                "sandbox".into(),
                "false".into(),
                "eval".into(),
                "--expr".into(),
                "foo".into()
            ]),
            Some("eval")
        );
    }

    /// Flags in front of the subcommand: `-L`, `--log-format=raw` and `--`
    /// are skipped.
    #[test]
    fn operation_after_short_flag_attached_value_and_double_dash() {
        assert_eq!(
            nix_operation(&args(&["-L", "search", "nixpkgs", "jq"])),
            Some("search")
        );
        assert_eq!(
            nix_operation(&args(&["--log-format=raw", "search", "nixpkgs", "jq"])),
            Some("search")
        );
        assert_eq!(
            nix_operation(&args(&["--", "search", "nixpkgs", "jq"])),
            Some("search")
        );
        assert_eq!(nix_operation(&args(&["--offline"])), None);
    }

    const TEST_EXE: &str = "/usr/local/bin/rtk";

    fn svec(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn wp(tool: &str, args: &[&str]) -> Option<WrapPoint> {
        find_wrap_point(tool, &svec(args))
    }

    #[test]
    fn test_detects_modern_c_flag() {
        assert_eq!(
            wp("nix", &["develop", "-c", "cargo", "test"]),
            Some(WrapPoint {
                prefix_len: 2,
                wrapped: svec(&["cargo", "test"]),
                form: WrapForm::ArgvTail,
            })
        );
    }

    #[test]
    fn test_detects_long_command_flag() {
        assert_eq!(
            wp("nix", &["develop", "--command", "git", "status"]),
            Some(WrapPoint {
                prefix_len: 2,
                wrapped: svec(&["git", "status"]),
                form: WrapForm::ArgvTail,
            })
        );
    }

    #[test]
    fn test_modern_marker_after_other_flags() {
        assert_eq!(
            wp("nix", &["develop", "--unpack", "-c", "cargo", "test"]),
            Some(WrapPoint {
                prefix_len: 3,
                wrapped: svec(&["cargo", "test"]),
                form: WrapForm::ArgvTail,
            })
        );
    }

    #[test]
    fn test_rejects_repeated_command_flags() {
        // nix joins repeated --command values with '\n'; nesting would
        // silently drop every segment after the first.
        assert_eq!(
            wp("nix", &["develop", "--command", "a", "--command", "b"]),
            None
        );
    }

    #[test]
    fn test_rejects_marker_without_wrapped_args() {
        assert_eq!(wp("nix", &["develop", "-c"]), None);
        assert_eq!(wp("nix", &["develop", "--command"]), None);
    }

    #[test]
    fn test_rejects_empty_wrapped_token() {
        assert_eq!(wp("nix", &["develop", "-c", ""]), None);
    }

    #[test]
    fn test_no_wrap_point_without_marker() {
        assert_eq!(wp("nix", &[]), None);
        assert_eq!(wp("nix", &["build"]), None);
        assert_eq!(wp("nix", &["flake", "show"]), None);
    }

    #[test]
    fn test_dashdash_positionals_are_not_a_wrap_point() {
        // Post-`--` args belong to the flake's app (run) or parse as more
        // installables (shell); inserting rtk there would corrupt execution.
        assert_eq!(
            wp(
                "nix",
                &["run", "nixpkgs#hello", "--", "hello", "--greeting"]
            ),
            None
        );
        assert_eq!(
            wp("nix", &["shell", "nixpkgs#cargo", "--", "cargo", "test"]),
            None
        );
    }

    #[test]
    fn test_legacy_shell_single_token_forms() {
        assert_eq!(
            wp("nix-shell", &["--pure", "--run", "cargo test"]),
            Some(WrapPoint {
                prefix_len: 2,
                wrapped: svec(&["cargo", "test"]),
                form: WrapForm::ShellString,
            })
        );
        assert_eq!(
            wp("nix-shell", &["-c", "git status --short"]),
            Some(WrapPoint {
                prefix_len: 1,
                wrapped: svec(&["git", "status", "--short"]),
                form: WrapForm::ShellString,
            })
        );
    }

    #[test]
    fn test_legacy_rejects_multiple_markers_and_missing_value() {
        assert_eq!(wp("nix-shell", &["--command", "a b", "--run", "c d"]), None);
        assert_eq!(wp("nix-shell", &["--command"]), None);
    }

    #[test]
    fn test_nix_build_env_never_wrap() {
        assert_eq!(wp("nix-build", &["-c", "cargo test"]), None);
        assert_eq!(wp("nix-env", &["-c", "cargo test"]), None);
    }

    fn nrta(tokens: &[&str]) -> Option<Vec<String>> {
        nested_rtk_argv(&svec(tokens), Path::new(TEST_EXE))
    }

    #[test]
    fn test_nested_argv_accepts_routable_tool() {
        // The leading "rtk" token is replaced by the current exe path, so the
        // nested argv runs rtk even when it is not on the env's PATH.
        assert_eq!(
            nrta(&["cargo", "test"]),
            Some(svec(&[TEST_EXE, "cargo", "test"]))
        );
    }

    #[test]
    fn test_nested_argv_rejects_compound_command() {
        // rewrite_command rewrites compounds segment-wise; that is not a pure
        // "rtk " prefix insertion, so delegation must not happen.
        assert_eq!(nrta(&["cd", "x", "&&", "cargo", "test"]), None);
    }

    #[test]
    fn test_nested_argv_rejects_compound_even_with_routable_first_segment() {
        // When only the first segment is routable the rewrite inserts at
        // position 0, which would pass the prefix check; compounds must fall
        // back regardless so no command is left unfiltered.
        assert_eq!(
            nrta(&["git", "log", "--oneline", "-2", "&&", "echo", "done"]),
            None
        );
        assert_eq!(nrta(&["cargo", "test", "|", "tee", "log.txt"]), None);
        assert_eq!(nrta(&["git", "status", ";", "git", "diff"]), None);
    }

    #[test]
    fn test_nested_argv_rejects_unknown_tool() {
        // Interactive shells and unroutable programs stay on the generic path.
        assert_eq!(nrta(&["zsh"]), None);
        assert_eq!(nrta(&["zsh", "-l"]), None);
    }

    #[test]
    fn test_nested_argv_rejects_whitespace_mangling() {
        // Re-splitting must reproduce the original token shape plus the
        // inserted "rtk"; a token with embedded spaces cannot survive.
        assert_eq!(nrta(&["echo", "hello world"]), None);
    }

    #[test]
    fn test_nested_argv_rejects_already_rtk_prefixed() {
        assert_eq!(nrta(&["rtk", "cargo", "test"]), None);
    }

    #[test]
    fn test_spawn_argv_modern_form() {
        assert_eq!(
            nested_spawn_argv(
                "nix",
                &svec(&["develop", "-c", "cargo", "test"]),
                Path::new(TEST_EXE)
            ),
            Some(svec(&["nix", "develop", "-c", TEST_EXE, "cargo", "test"]))
        );
    }

    #[test]
    fn test_spawn_argv_shell_string_form_preserves_trailing_flags() {
        assert_eq!(
            nested_spawn_argv(
                "nix-shell",
                &svec(&["-p", "hello", "--run", "cargo test", "--pure"]),
                Path::new(TEST_EXE)
            ),
            Some(svec(&[
                "nix-shell",
                "-p",
                "hello",
                "--run",
                "/usr/local/bin/rtk cargo test",
                "--pure"
            ]))
        );
    }

    #[test]
    fn test_spawn_argv_falls_back_for_unroutable_inner() {
        assert_eq!(
            nested_spawn_argv("nix", &svec(&["develop", "-c", "zsh"]), Path::new(TEST_EXE)),
            None
        );
    }
}
