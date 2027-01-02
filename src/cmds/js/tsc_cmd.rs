//! Filters TypeScript compiler (`tsc --noEmit`) and `pnpm typecheck` output,
//! stripping lifecycle/pretty noise and grouping diagnostics by file.

use crate::core::arg_tokenizer::{TokenKind, tokenize};
use crate::core::args_utils::restore_double_dash;
use crate::core::runner;
use crate::core::shell::display_args;
use crate::core::truncate::{CAP_WARNINGS, reduced};
use crate::core::user_dirs;
use crate::core::utils::{MissingTool, exec_runner, strip_ansi, tool_exec, tool_exists};
use anyhow::Result;
use regex::Regex;
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::LazyLock;

/// Cap on the non-empty lines kept when RTK cannot parse failure output. With
/// tee disabled (`RTK_TEE=0`, `config.tee.enabled = false`) these lines are the
/// only surviving copy of the failure.
const MAX_UNPARSED_LINES: usize = CAP_WARNINGS;
/// tsc, npx, and pnpm print the cause first (`Unknown compiler option`,
/// `ERR_PNPM_NO_SCRIPT`, `This is not the tsc command`) and boilerplate after
/// it, so spending the whole cap on a tail would drop the cause.
const MAX_UNPARSED_HEAD_LINES: usize = reduced(MAX_UNPARSED_LINES, 5);

static TSC_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+?)\((\d+),(\d+)\):\s+(error|warning)\s+(TS\d+):\s+(.+)$").unwrap()
});
/// `--pretty` layout: `file:line:col - error TSxxxx: message` (ANSI already stripped).
static TSC_PRETTY_ERROR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+?):(\d+):(\d+)\s+-\s+(error|warning)\s+(TS\d+):\s+(.+)$").unwrap()
});
static TSC_GLOBAL_ERROR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(error|warning)\s+(TS\d+):\s+(.+)$").unwrap());

/// npm/pnpm lifecycle header: `> @scope/pkg@1.0.0 typecheck /abs/path/to/pkg`
/// (the second group is the script directory).
static LIFECYCLE_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^>\s+\S+@\S+\s+(\S+)(?:\s+(.+))?$").unwrap());
/// pnpm recursive start banner: `packages/api typecheck$ tsc --noEmit`
static PNPM_WORKSPACE_START: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([A-Za-z0-9_./@-]+)\s+(?:typecheck|check-types|tsc|check)\$\s+(.+)$").unwrap()
});
/// pnpm recursive stream prefix: `apps/web typecheck: src/index.ts(1,1): error TS...`
static PNPM_WORKSPACE_STREAM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([A-Za-z0-9_./@-]+)\s+(?:typecheck|check-types|tsc|check):\s?(.*)$").unwrap()
});
/// Turborepo task prefix: `@acme/web:typecheck: src/index.ts(1,1): error TS...`
static TURBO_TASK_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([A-Za-z0-9_./@-]+):(?:typecheck|check-types|tsc|check):\s?(.*)$").unwrap()
});
/// `tsc` footer: `Found 4 errors in 2 files.` / `Found 0 errors. Watching for file changes.`
static TSC_FOUND_FOOTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^Found \d+ errors?\b").unwrap());
/// A numbered `--pretty` source frame or error-summary row.
static PRETTY_NUMBERED_ROW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*\d+\s+\S+.*$").unwrap());
/// `--pretty` related-span location pointer: `  src/index.ts:2:17`
static PRETTY_RELATED_LOC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\S+:\d+:\d+$").unwrap());

struct Diagnostic<'a> {
    file: Option<&'a str>,
    line: Option<&'a str>,
    code: &'a str,
    message: &'a str,
    pretty: bool,
}

struct TsError {
    file: Option<String>,
    line: Option<usize>,
    code: String,
    message: String,
    context_lines: Vec<String>,
}

/// Match default, `--pretty`, and file-less TypeScript diagnostics without allocating.
fn parse_diagnostic(line: &str) -> Option<Diagnostic<'_>> {
    if let Some(caps) = TSC_ERROR.captures(line) {
        return Some(Diagnostic {
            file: caps.get(1).map(|value| value.as_str()),
            line: caps.get(2).map(|value| value.as_str()),
            code: caps.get(5)?.as_str(),
            message: caps.get(6)?.as_str(),
            pretty: false,
        });
    }
    if let Some(caps) = TSC_PRETTY_ERROR.captures(line) {
        return Some(Diagnostic {
            file: caps.get(1).map(|value| value.as_str()),
            line: caps.get(2).map(|value| value.as_str()),
            code: caps.get(5)?.as_str(),
            message: caps.get(6)?.as_str(),
            pretty: true,
        });
    }
    let caps = TSC_GLOBAL_ERROR.captures(line)?;
    Some(Diagnostic {
        file: None,
        line: None,
        code: caps.get(2)?.as_str(),
        message: caps.get(3)?.as_str(),
        pretty: false,
    })
}

/// Script names that run a TypeScript check. Used only when npm/pnpm prints the
/// lifecycle header without echoing the command it runs.
const TSC_SCRIPT_NAMES: &[&str] = &["typecheck", "type-check", "check-types", "tsc", "check"];

/// True when `token` names a tsc-family compiler (`tsc`, `vue-tsc`,
/// `node_modules/.bin/tsc`, `.../vue-tsc.js`). Checkers with their own output
/// format (`pyright`, `eslint`, codegen wrappers) do not qualify.
fn is_tsc_binary(token: &str) -> bool {
    let base = token
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`'))
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(token);
    // Only real executable suffixes name the binary: `vue-tsc.js` is the
    // compiler, while `src/tsc.py` is a user script that happens to contain
    // `tsc` in its name.
    let stem = match base.rsplit_once('.') {
        Some((stem, "js" | "mjs" | "cjs" | "cmd" | "bat" | "exe")) => stem,
        _ => base,
    };
    matches!(stem, "tsc" | "tsgo" | "tsc-watch") || stem.ends_with("-tsc")
}

/// Commands that hand the rest of their arguments to another binary
/// (`npx tsc`, `pnpm exec tsc`, `node .../vue-tsc.js`).
const SCRIPT_COMMAND_RUNNERS: &[&str] = &[
    "npx",
    "pnpx",
    "bunx",
    "pnpm",
    "npm",
    "yarn",
    "bun",
    "node",
    "env",
    "cross-env",
    "exec",
];

/// Shell operators that start a new simple command in a script body.
static SCRIPT_COMMAND_SEPARATOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*(?:&&|\|\||;|\n|\|)\s*").unwrap());

/// True when the first real command word of `segment` is a tsc-family binary.
/// Arguments are never inspected: `pyright src/tsc.py` names pyright, and a
/// path argument that contains `tsc` does not make the segment a tsc run.
fn segment_runs_tsc(segment: &str) -> bool {
    let tokens = segment
        .split_whitespace()
        .map(|token| token.trim_matches(|c: char| matches!(c, '"' | '\'' | '`')))
        .filter(|token| !token.is_empty());
    for token in tokens {
        // `NODE_OPTIONS=... tsc --noEmit`
        if token.contains('=') && !token.starts_with('-') {
            continue;
        }
        if SCRIPT_COMMAND_RUNNERS.contains(&token) {
            continue;
        }
        // A runner flag: `npx --yes tsc --noEmit`.
        if token.starts_with('-') {
            continue;
        }
        return is_tsc_binary(token);
    }
    false
}

/// True when a script command (`tsc --noEmit`, `npx tsc -p .`,
/// `node ./node_modules/vue-tsc/bin/vue-tsc.js`) runs a tsc-family compiler.
/// Every simple command in a `&&`/`||`/`;`/`|` chain must be tsc-family: a
/// `typecheck` script that also runs pyright keeps its own output.
fn is_tsc_script_command(command: &str) -> bool {
    let command = command.trim().trim_start_matches('>').trim();
    if command.is_empty() {
        return false;
    }
    SCRIPT_COMMAND_SEPARATOR
        .split(command)
        .filter(|segment| !segment.trim().is_empty())
        .all(segment_runs_tsc)
}

/// True when the lifecycle header names a script that checks TypeScript.
fn is_tsc_script_name(script: &str) -> bool {
    TSC_SCRIPT_NAMES.contains(&script)
}

fn push_dump_line(summary: &mut String, line: &str) {
    summary.push_str(line);
    summary.push('\n');
}

fn clean_line(line: &str) -> Cow<'_, str> {
    if line.contains('\x1b') {
        Cow::Owned(strip_ansi(line))
    } else {
        Cow::Borrowed(line)
    }
}

/// True when `tsc` (or a `typecheck` script receiving forwarded `tsc` flags) is
/// asked to watch continuously or print compiler metadata rather than check and exit.
pub(crate) fn is_passthrough_tsc_args(args: &[String]) -> bool {
    let restored = restore_double_dash(args);
    let tokens = tokenize(&restored);
    tokens.iter().any(|t| match t.kind {
        TokenKind::Long => matches!(
            t.text,
            "watch"
                | "help"
                | "version"
                | "all"
                | "init"
                | "showConfig"
                | "listFiles"
                | "listFilesOnly"
        ),
        TokenKind::Short => matches!(t.text, "w" | "h" | "v" | "?"),
        // After `--` (e.g. `pnpm typecheck -- --watch` or `pnpm run typecheck -- --help`),
        // `Dialect::Posix` classifies tokens as Positional; inspect those forwarded flags too.
        TokenKind::Positional => {
            matches!(
                t.text,
                "-w" | "--watch"
                    | "-h"
                    | "--help"
                    | "-v"
                    | "--version"
                    | "--all"
                    | "--init"
                    | "--showConfig"
                    | "--listFiles"
                    | "--listFilesOnly"
            ) || t.text.starts_with("--watch=")
        }
        TokenKind::DashDash => false,
    })
}

/// `runner` is the package runner the user named (`bunx tsc`, `npx tsc`), or
/// None for a bare `rtk tsc` where nothing was specified and detection applies.
pub fn run(runner: Option<&str>, args: &[String], verbose: u8) -> Result<i32> {
    let tsc_exists = tool_exists("tsc");

    // Fetch, not Fail: `npx tsc` fetched before this routing existed, and
    // rtk filters output rather than changing what a command does.
    let mut cmd = tool_exec(runner, "tsc", MissingTool::Fetch);

    for arg in args {
        cmd.arg(arg);
    }

    if verbose > 0 {
        let via = if tsc_exists && runner.is_none() {
            "tsc".to_string()
        } else {
            format!("{} tsc", exec_runner(runner, MissingTool::Fetch))
        };
        eprintln!("Running: {} {}", via, args.join(" "));
    }

    let args_display = display_args(args);
    if is_passthrough_tsc_args(args) {
        return runner::run(
            cmd,
            "tsc",
            &args_display,
            runner::RunMode::Passthrough,
            runner::RunOptions::default(),
        );
    }

    runner::run_filtered_with_exit(
        cmd,
        "tsc",
        &args_display,
        filter_tsc_output_with_exit,
        runner::RunOptions::with_tee("tsc"),
    )
}

/// Drop ANSI escapes, pnpm's rounded `Update available` notifier box, and
/// standalone pnpm `Progress:` / `+` / `-` bars while keeping every other line
/// (including user/script boxes like `╭ Build failed ╰`).
fn strip_ansi_and_pnpm_frames(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut frame: Option<Vec<String>> = None;

    for raw_line in raw.lines() {
        let cleaned = clean_line(raw_line).into_owned();
        let trimmed = cleaned.trim();

        if let Some(rows) = frame.as_mut() {
            rows.push(cleaned.clone());
            if trimmed.starts_with('╰') {
                let closed = frame.take().unwrap_or_default();
                if !closed.iter().any(|r| r.contains("Update available")) {
                    out.extend(closed);
                }
            }
            continue;
        }
        if trimmed.starts_with('╭') {
            frame = Some(vec![cleaned]);
            continue;
        }

        let is_progress = trimmed.starts_with("Progress:") || trimmed.contains("| Progress:");
        let is_bar = !trimmed.is_empty() && trimmed.chars().all(|c| c == '+' || c == '-');
        if is_progress || is_bar {
            continue;
        }

        out.push(cleaned);
    }

    if let Some(unclosed) = frame {
        out.extend(unclosed);
    }

    out
}

fn normalize_slashes(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    if replaced.len() > 1 {
        replaced.trim_end_matches('/').to_string()
    } else {
        replaced
    }
}

fn longest_common_dir(dirs: &[&str]) -> Option<String> {
    let first = *dirs.first()?;
    let first_parts: Vec<&str> = first.split('/').collect();
    let mut shared_len = first_parts.len();

    for dir in &dirs[1..] {
        let parts: Vec<&str> = dir.split('/').collect();
        shared_len = shared_len.min(parts.len());
        for idx in 0..shared_len {
            if first_parts[idx] != parts[idx] {
                shared_len = idx;
                break;
            }
        }
    }

    let lcp = first_parts[..shared_len].join("/");
    if lcp.is_empty() || lcp == "/" || (lcp.len() == 2 && lcp.ends_with(':')) {
        None
    } else {
        Some(lcp)
    }
}

fn collect_strip_roots(cwd: Option<&Path>, lines: &[String]) -> Vec<String> {
    let mut roots: Vec<String> = Vec::new();
    if let Some(dir) = cwd {
        let norm = normalize_slashes(&dir.to_string_lossy());
        if !norm.is_empty() && norm != "/" {
            roots.push(norm);
        }
    }

    let mut lifecycle_dirs: Vec<String> = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if let Some(caps) = LIFECYCLE_HEADER.captures(trimmed)
            && let Some(dir_match) = caps.get(2)
        {
            let norm = normalize_slashes(dir_match.as_str().trim());
            if !norm.is_empty() && norm != "/" && !lifecycle_dirs.contains(&norm) {
                lifecycle_dirs.push(norm);
            }
        }
    }

    if lifecycle_dirs.len() == 1 {
        roots.push(lifecycle_dirs.remove(0));
    } else if lifecycle_dirs.len() > 1 {
        let refs: Vec<&str> = lifecycle_dirs.iter().map(String::as_str).collect();
        if let Some(common) = longest_common_dir(&refs) {
            roots.push(common);
        }
    }

    roots.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    roots.dedup();
    roots
}

fn is_absolute_or_drive_path(path: &str) -> bool {
    path.starts_with('/')
        || (path.len() >= 3
            && path.as_bytes()[0].is_ascii_alphabetic()
            && path.as_bytes()[1] == b':'
            && path.as_bytes()[2] == b'/')
}

fn normalize_diagnostic_file(
    raw_file: &str,
    pkg_context: Option<&str>,
    strip_roots: &[String],
) -> String {
    let mut normalized = raw_file.replace('\\', "/");

    for root in strip_roots {
        if let Some(rest) = normalized
            .strip_prefix(root.as_str())
            .and_then(|tail| tail.strip_prefix('/'))
        {
            normalized = rest.to_string();
            break;
        }
    }

    while let Some(stripped) = normalized.strip_prefix("./") {
        normalized = stripped.to_string();
    }

    if let Some(pkg) = pkg_context
        && !pkg.is_empty()
        && pkg != "."
        && !is_absolute_or_drive_path(&normalized)
    {
        let pkg_norm = normalize_slashes(pkg);
        let prefix = format!("{pkg_norm}/");
        if !normalized.starts_with(&prefix) {
            normalized = format!("{pkg_norm}/{normalized}");
        }
    }

    normalized
}

struct UnwrappedLine<'a> {
    text: &'a str,
    pkg: Option<&'a str>,
    is_boilerplate: bool,
    reset_active_pkg: bool,
    set_active_pkg: Option<&'a str>,
    /// The banner names a script that runs a non-tsc checker, so the line is not
    /// pnpm boilerplate and the output must not be described as TypeScript.
    non_tsc_script: bool,
}

fn unwrap_workspace_line<'a>(line: &'a str, active_pkg: Option<&'a str>) -> UnwrappedLine<'a> {
    let trimmed = line.trim();

    if let Some(caps) = PNPM_WORKSPACE_START.captures(trimmed)
        && let (Some(pkg), Some(command)) = (caps.get(1), caps.get(2))
    {
        if !is_tsc_script_command(command.as_str()) {
            return UnwrappedLine {
                text: trimmed,
                pkg: Some(pkg.as_str()),
                is_boilerplate: false,
                reset_active_pkg: false,
                set_active_pkg: Some(pkg.as_str()),
                non_tsc_script: true,
            };
        }
        return UnwrappedLine {
            text: "",
            pkg: None,
            is_boilerplate: true,
            reset_active_pkg: false,
            set_active_pkg: Some(pkg.as_str()),
            non_tsc_script: false,
        };
    }

    if let Some(caps) = PNPM_WORKSPACE_STREAM.captures(line)
        && let (Some(pkg), Some(rest)) = (caps.get(1), caps.get(2))
    {
        let payload = rest.as_str();
        let payload_trimmed = payload.trim();
        if payload_trimmed.is_empty()
            || matches!(payload_trimmed, "Done" | "Failed")
            || payload_trimmed.starts_with("Running ")
        {
            return UnwrappedLine {
                text: "",
                pkg: None,
                is_boilerplate: true,
                reset_active_pkg: matches!(payload_trimmed, "Done" | "Failed"),
                set_active_pkg: None,
                non_tsc_script: false,
            };
        }
        return UnwrappedLine {
            text: payload,
            pkg: Some(pkg.as_str()),
            is_boilerplate: false,
            reset_active_pkg: false,
            set_active_pkg: None,
            non_tsc_script: false,
        };
    }

    if let Some(caps) = TURBO_TASK_PREFIX.captures(line)
        && let (Some(pkg), Some(rest)) = (caps.get(1), caps.get(2))
    {
        let payload = rest.as_str();
        let payload_trimmed = payload.trim();
        if payload_trimmed.is_empty()
            || payload_trimmed.starts_with("cache miss,")
            || payload_trimmed.starts_with("cache hit,")
        {
            return UnwrappedLine {
                text: "",
                pkg: None,
                is_boilerplate: true,
                reset_active_pkg: false,
                set_active_pkg: None,
                non_tsc_script: false,
            };
        }
        return UnwrappedLine {
            text: payload,
            pkg: Some(pkg.as_str()),
            is_boilerplate: false,
            reset_active_pkg: false,
            set_active_pkg: None,
            non_tsc_script: false,
        };
    }

    if let Some(rest) = line
        .strip_prefix("│ ")
        .or_else(|| (trimmed == "│").then_some(""))
    {
        return UnwrappedLine {
            text: rest,
            pkg: active_pkg,
            is_boilerplate: false,
            reset_active_pkg: false,
            set_active_pkg: None,
            non_tsc_script: false,
        };
    }

    if trimmed.starts_with("└─ Failed in ") || trimmed.starts_with("└─ Done in ") {
        return UnwrappedLine {
            text: "",
            pkg: None,
            is_boilerplate: true,
            reset_active_pkg: true,
            set_active_pkg: None,
            non_tsc_script: false,
        };
    }

    UnwrappedLine {
        text: line,
        pkg: active_pkg,
        is_boilerplate: false,
        reset_active_pkg: false,
        set_active_pkg: None,
        non_tsc_script: false,
    }
}

/// True for `--pretty` source snippets, tilde underlines, related-span headers,
/// and verbose `"The expected type comes from..."` follow-up lines.
fn is_pretty_or_verbose_followup(trimmed: &str) -> bool {
    trimmed.is_empty()
        || trimmed.chars().all(|c| c == '~' || c == '^')
        || PRETTY_RELATED_LOC.is_match(trimmed)
        || trimmed.starts_with("The expected type comes from ")
        || trimmed.ends_with(" is declared here.")
}

/// pnpm/turbo footer noise that carries no diagnostic, plus watch-mode banners.
/// Script lifecycle headers and their `> command` echoes are handled separately:
/// only the ones that actually run a tsc-family compiler are noise.
fn is_pnpm_footer_noise(trimmed: &str) -> bool {
    (trimmed.starts_with("Scope: ") && trimmed.contains("workspace project"))
        || trimmed.starts_with("ELIFECYCLE")
        || trimmed.starts_with("Watching for file changes.")
        || trimmed.starts_with("Starting compilation in watch mode")
        || trimmed.starts_with("File change detected. Starting incremental compilation")
}

/// Format an unparsed non-zero exit (missing `tsconfig.json`, `ERR_PNPM_NO_SCRIPT`,
/// invalid CLI option, or wrapper error) with head+tail preservation so a non-zero
/// exit never masquerades as `"No errors found"`.
fn format_unparsed_failure(raw: &str, exit_code: i32) -> String {
    let mut summary = format!(
        "TypeScript: compiler exited with code {exit_code}, but RTK parsed no diagnostics\n"
    );

    let cleaned_lines = strip_ansi_and_pnpm_frames(raw);

    if raw.len() < crate::core::tee::MIN_TEE_SIZE {
        for line in &cleaned_lines {
            if line.trim().is_empty() {
                continue;
            }
            push_dump_line(&mut summary, line);
        }
        return summary;
    }

    let head_len = MAX_UNPARSED_HEAD_LINES.min(MAX_UNPARSED_LINES);
    let tail_len = MAX_UNPARSED_LINES.saturating_sub(head_len);
    let mut head: Vec<&str> = Vec::with_capacity(head_len);
    let mut tail: VecDeque<&str> = VecDeque::with_capacity(tail_len);
    let mut total = 0;

    for line in &cleaned_lines {
        if line.trim().is_empty() {
            continue;
        }
        total += 1;
        if head.len() < head_len {
            head.push(line.as_str());
            continue;
        }
        if tail_len == 0 {
            continue;
        }
        if tail.len() == tail_len {
            tail.pop_front();
        }
        tail.push_back(line.as_str());
    }

    let hidden = total - head.len() - tail.len();
    for line in head {
        push_dump_line(&mut summary, line);
    }
    if hidden > 0 {
        summary.push_str(&format!("... +{hidden} more lines\n"));
    }
    for line in tail {
        push_dump_line(&mut summary, line);
    }
    summary
}

/// `Found 0 errors and 3 warnings.` reports warnings even though the error count
/// is zero; that line is the run's result, not boilerplate.
fn footer_reports_warnings(trimmed: &str) -> bool {
    static FOOTER_WARNINGS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:\band\s+|,\s*)(\d+) warnings?").unwrap());
    FOOTER_WARNINGS
        .captures(trimmed)
        .and_then(|caps| caps.get(1))
        .is_some_and(|count| count.as_str() != "0")
}

struct ParsedTscOutput {
    errors: Vec<TsError>,
    saw_boilerplate: bool,
    other_lines: Vec<String>,
    /// Lines as printed (ANSI and pnpm frames already dropped).
    raw_lines: Vec<String>,
    /// A `typecheck` script that runs a checker RTK cannot interpret (pyright,
    /// eslint, codegen, ...), so the run must not be described as TypeScript.
    non_tsc_script: bool,
}

impl ParsedTscOutput {
    /// The output of a non-tsc script, or `None` when there is nothing to show.
    fn non_tsc_passthrough(&self) -> Option<String> {
        if !self.non_tsc_script {
            return None;
        }
        let joined = self.raw_lines.join("\n");
        (!joined.trim().is_empty()).then_some(joined)
    }
}

fn parse_tsc_stream(output: &str, cwd: Option<&Path>) -> ParsedTscOutput {
    let lines = strip_ansi_and_pnpm_frames(output);
    let strip_roots = collect_strip_roots(cwd, &lines);

    let mut errors: Vec<TsError> = Vec::new();
    let mut saw_boilerplate = false;
    let mut in_pretty_summary_table = false;
    let mut active_pkg: Option<&str> = None;
    let mut other_lines: Vec<String> = Vec::new();
    let mut non_tsc_script = false;

    let mut i = 0;
    while i < lines.len() {
        let unwrapped = unwrap_workspace_line(&lines[i], active_pkg);
        non_tsc_script |= unwrapped.non_tsc_script;
        if let Some(pkg) = unwrapped.set_active_pkg {
            active_pkg = Some(pkg);
        } else if unwrapped.reset_active_pkg {
            active_pkg = None;
        }
        if unwrapped.is_boilerplate {
            saw_boilerplate = true;
            i += 1;
            continue;
        }

        let line = unwrapped.text;
        let trimmed = line.trim();

        if trimmed.is_empty() {
            in_pretty_summary_table = false;
            i += 1;
            continue;
        }

        // npm/pnpm lifecycle: `> pkg@version script /dir` followed by the echoed
        // command. Both are boilerplate only when the command is a tsc-family
        // compiler; a `typecheck` script that runs pyright/eslint keeps its own
        // output, or RTK would report another tool's run as `No errors found`.
        if let Some(caps) = LIFECYCLE_HEADER.captures(trimmed) {
            let script = caps.get(1).map_or("", |value| value.as_str());
            let mut next = i + 1;
            while next < lines.len() && lines[next].trim().is_empty() {
                next += 1;
            }
            let echo = lines
                .get(next)
                .map(|line| unwrap_workspace_line(line, active_pkg))
                .filter(|unwrapped| !unwrapped.is_boilerplate)
                .map(|unwrapped| unwrapped.text.trim())
                .filter(|line| line.starts_with("> "));
            if let Some(echo) = echo {
                if is_tsc_script_command(echo) {
                    saw_boilerplate = true;
                    i = next + 1;
                    continue;
                }
                non_tsc_script = true;
                other_lines.push(trimmed.to_string());
                i += 1;
                continue;
            }
            if is_tsc_script_name(script) {
                saw_boilerplate = true;
                i += 1;
                continue;
            }
            non_tsc_script = true;
            other_lines.push(trimmed.to_string());
            i += 1;
            continue;
        }

        // A bare echoed script command (`> tsc --noEmit`, or `> pyright` after
        // a workspace/turbo prefix was unwrapped). It is boilerplate only when
        // it runs a tsc-family compiler; otherwise the run belongs to another
        // checker whose output must survive.
        if let Some(command) = trimmed.strip_prefix("> ") {
            if is_tsc_script_command(command) {
                saw_boilerplate = true;
            } else {
                non_tsc_script = true;
                other_lines.push(trimmed.to_string());
            }
            i += 1;
            continue;
        }

        if in_pretty_summary_table {
            if PRETTY_NUMBERED_ROW.is_match(line) {
                i += 1;
                continue;
            }
            in_pretty_summary_table = false;
        }

        if trimmed == "Errors  Files" {
            in_pretty_summary_table = true;
            saw_boilerplate = true;
            i += 1;
            continue;
        }

        if TSC_FOUND_FOOTER.is_match(trimmed) {
            // `Found 0 errors and 3 warnings.` is the run's result, not noise.
            if footer_reports_warnings(trimmed) {
                other_lines.push(trimmed.to_string());
            }
            saw_boilerplate = true;
            i += 1;
            continue;
        }

        if is_pnpm_footer_noise(trimmed) {
            saw_boilerplate = true;
            i += 1;
            continue;
        }

        if let Some(diagnostic) = parse_diagnostic(line) {
            let normalized_file = diagnostic
                .file
                .map(|f| normalize_diagnostic_file(f, unwrapped.pkg, &strip_roots));
            let mut err = TsError {
                file: normalized_file,
                line: diagnostic.line.and_then(|value| value.parse().ok()),
                code: diagnostic.code.to_string(),
                message: diagnostic.message.to_string(),
                context_lines: Vec::new(),
            };

            // Capture indented diagnostic chains while dropping `--pretty` source
            // frames, tilde carets, related-span blocks, and `"The expected type
            // comes from..."` lines.
            i += 1;
            let mut after_blank = false;
            let mut skipping_related_span = false;
            while i < lines.len() {
                let next_unwrapped = unwrap_workspace_line(&lines[i], active_pkg);
                if next_unwrapped.is_boilerplate || next_unwrapped.pkg != unwrapped.pkg {
                    break;
                }
                let next = next_unwrapped.text;
                let next_trimmed = next.trim();
                if next_trimmed.is_empty() {
                    if !diagnostic.pretty {
                        break;
                    }
                    after_blank = true;
                    // A related span ends at a blank line. Consecutive spans each
                    // re-open their own block via `PRETTY_RELATED_LOC`, so clearing
                    // here keeps skipping them while letting a following indented
                    // non-TS line (`  at Object.<anonymous> ...`, `  FATAL: ...`)
                    // survive as output context.
                    skipping_related_span = false;
                    i += 1;
                    continue;
                }

                // Pretty output can put a blank line before unindented source frames.
                if diagnostic.pretty
                    && PRETTY_NUMBERED_ROW.is_match(next)
                    && let Some(marker_line) = lines.get(i + 1)
                    && {
                        let marker = unwrap_workspace_line(marker_line, active_pkg);
                        let underline = marker.text.trim();
                        marker.pkg == unwrapped.pkg
                            && !underline.is_empty()
                            && underline.chars().all(|c| c == '~' || c == '^')
                    }
                {
                    i += 2;
                    after_blank = true;
                    continue;
                }

                let indented = next.starts_with("  ") || next.starts_with('\t');
                if indented {
                    // A related-span pointer opens a block whose source lines and
                    // `"The expected type comes from..."` tail are all noise.
                    if PRETTY_RELATED_LOC.is_match(next_trimmed) {
                        skipping_related_span = true;
                    }
                    if skipping_related_span || is_pretty_or_verbose_followup(next_trimmed) {
                        i += 1;
                        continue;
                    }
                }
                if after_blank || !indented || parse_diagnostic(next).is_some() {
                    break;
                }

                err.context_lines.push(next_trimmed.to_string());
                i += 1;
            }

            errors.push(err);
        } else {
            let original = &lines[i];
            // The box reporter puts the workspace name only on the start banner.
            if let Some(pkg) = unwrapped.pkg
                && original.starts_with("│ ")
            {
                other_lines.push(format!("{pkg}: {line}"));
            } else {
                other_lines.push(original.clone());
            }
            i += 1;
        }
    }

    ParsedTscOutput {
        errors,
        saw_boilerplate,
        other_lines,
        raw_lines: lines,
        non_tsc_script,
    }
}

fn render_grouped_errors(errors: &[TsError]) -> String {
    let global_errors: Vec<&TsError> = errors.iter().filter(|err| err.file.is_none()).collect();

    // Group file-scoped diagnostics without counting the global bucket as a file.
    let mut by_file: HashMap<&str, Vec<&TsError>> = HashMap::new();
    for err in errors {
        if let Some(file) = err.file.as_deref() {
            by_file.entry(file).or_default().push(err);
        }
    }

    // Count by error code for summary
    let mut by_code: HashMap<&str, usize> = HashMap::new();
    for err in errors {
        *by_code.entry(err.code.as_str()).or_insert(0) += 1;
    }

    let mut result = if by_file.is_empty() {
        format!("TypeScript: {} errors\n", errors.len())
    } else {
        format!(
            "TypeScript: {} errors in {} files\n",
            errors.len(),
            by_file.len()
        )
    };

    // Top error codes summary (compact, one line, deterministic tie-breaker)
    let mut code_counts: Vec<_> = by_code.into_iter().collect();
    code_counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));

    if code_counts.len() > 1 {
        let codes_str: Vec<String> = code_counts
            .iter()
            .take(5)
            .map(|(code, count)| format!("{code} ({count}x)"))
            .collect();
        result.push_str(&format!("Top codes: {}\n\n", codes_str.join(", ")));
    } else {
        result.push('\n');
    }

    if !global_errors.is_empty() {
        result.push_str(&format!("global ({} errors)\n", global_errors.len()));
        for err in global_errors {
            result.push_str(&format!("  {} {}\n", err.code, err.message));
            for ctx in &err.context_lines {
                result.push_str(&format!("    {}\n", ctx));
            }
        }
        result.push('\n');
    }

    // Files sorted by error count descending, then filename ascending for determinism.
    let mut files_sorted: Vec<_> = by_file.into_iter().collect();
    files_sorted.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(b.0)));

    // Show every error per file — no limits
    for (file, file_errors) in &files_sorted {
        result.push_str(&format!("{} ({} errors)\n", file, file_errors.len()));

        for err in file_errors {
            result.push_str(&format!(
                "  L{}: {} {}\n",
                err.line.unwrap_or(0),
                err.code,
                err.message
            ));
            for ctx in &err.context_lines {
                result.push_str(&format!("    {}\n", ctx));
            }
        }
        result.push('\n');
    }

    result.trim().to_string()
}

/// Exit-code-aware filter shared by `rtk tsc` and `rtk pnpm typecheck`.
pub(crate) fn filter_tsc_output_with_exit(raw: &str, exit_code: i32) -> String {
    let cwd = user_dirs::working_dir();
    filter_tsc_output_with_cwd_and_exit(raw, cwd.as_deref(), exit_code)
}

fn filter_tsc_output_with_cwd_and_exit(raw: &str, cwd: Option<&Path>, exit_code: i32) -> String {
    let parsed = parse_tsc_stream(raw, cwd);

    if !parsed.errors.is_empty() {
        let mut result = render_grouped_errors(&parsed.errors);
        if !parsed.other_lines.is_empty() {
            result.push_str("\n\n");
            result.push_str(&parsed.other_lines.join("\n"));
        }
        return result;
    }

    // `pnpm typecheck` may run pyright, eslint, or codegen under that script
    // name. RTK cannot interpret their output, so it is shown as printed: a
    // false `No errors found` is worse than the lines the script emitted.
    if let Some(passthrough) = parsed.non_tsc_passthrough() {
        return passthrough;
    }

    if exit_code != 0 {
        return format_unparsed_failure(raw, exit_code);
    }

    if raw.trim().is_empty() {
        return String::new();
    }

    // Exit 0 still reports warnings (`Found 0 errors and 3 warnings.`,
    // `WARN ...`): those lines are the run's result, so they beat the clean
    // summary tsc itself prints only when nothing else survived.
    if !parsed.other_lines.is_empty() {
        return parsed.other_lines.join("\n");
    }

    "TypeScript: No errors found".to_string()
}

/// Pure stdin/pipe filter (`rtk pipe -f tsc`), where exit status is unavailable.
pub(crate) fn filter_tsc_output(output: &str) -> String {
    let cwd = user_dirs::working_dir();
    let parsed = parse_tsc_stream(output, cwd.as_deref());

    if !parsed.errors.is_empty() {
        let mut rendered = render_grouped_errors(&parsed.errors);
        // No exit status here, so the surrounding lines (`sh: codegen: not
        // found`, `ERR_PNPM_RECURSIVE_FAIL`, `Summary: 3 fails`) are the only
        // failure context the user would otherwise lose.
        for line in &parsed.other_lines {
            rendered.push('\n');
            rendered.push_str(line);
        }
        return rendered;
    }

    if let Some(passthrough) = parsed.non_tsc_passthrough() {
        return passthrough;
    }

    if !parsed.other_lines.is_empty() {
        return parsed.other_lines.join("\n");
    }

    if parsed.saw_boilerplate {
        return "TypeScript: No errors found".to_string();
    }

    "TypeScript compilation completed".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tracking::estimate_tokens;

    #[test]
    fn test_filter_tsc_output() {
        let output = r#"
src/server/api/auth.ts(12,5): error TS2322: Type 'string' is not assignable to type 'number'.
src/server/api/auth.ts(15,10): error TS2345: Argument of type 'number' is not assignable to parameter of type 'string'.
src/components/Button.tsx(8,3): error TS2339: Property 'onClick' does not exist on type 'ButtonProps'.
src/components/Button.tsx(10,5): error TS2322: Type 'string' is not assignable to type 'number'.

Found 4 errors in 2 files.
"#;
        let result = filter_tsc_output(output);
        assert!(result.contains("TypeScript: 4 errors in 2 files"));
        assert!(result.contains("src/components/Button.tsx (2 errors)"));
        assert!(result.contains("src/server/api/auth.ts (2 errors)"));
        assert!(result.contains("TS2322"));
        assert!(!result.contains("Found 4 errors"));
    }

    #[test]
    fn test_filter_tsc_output_pretty_ansi_error() {
        let output = include_str!("../../../tests/fixtures/tsc_pretty_raw.txt");
        let result = filter_tsc_output(output);
        assert!(result.contains("TypeScript: 3 errors in 1 files"));
        assert!(result.contains("src/index.ts (3 errors)"));
        assert!(result.contains("L1:"));
        assert_eq!(result.matches("L4:").count(), 2);
        assert!(result.contains("TS2322"));
        assert!(!result.contains("\x1b["));
        assert!(!result.contains("const x: number"));
        assert!(!result.contains("The expected type comes from"));
    }

    #[test]
    fn test_filter_tsc_output_global_error() {
        let result =
            filter_tsc_output("error TS5058: The specified path does not exist: 'tsconfig.json'.");
        assert!(result.contains("TS5058"));
        assert!(result.contains("global (1 errors)"));
        assert!(!result.contains("completed"));
    }

    #[test]
    fn test_filter_tsc_output_global_error_continuation() {
        let output = include_str!("../../../tests/fixtures/tsc_global_config_error_raw.txt");
        let result = filter_tsc_output_with_exit(output, 2);
        assert!(result.contains("TypeScript: 1 errors"));
        assert!(result.contains("TS2688"));
        assert!(result.contains("The file is in the program because:"));
        assert!(result.contains("global (1 errors)"));
        assert!(!result.contains("parsed no diagnostics"));
    }

    #[test]
    fn test_every_error_message_shown() {
        let output = "\
src/api.ts(10,5): error TS2322: Type 'string' is not assignable to type 'number'.
src/api.ts(20,5): error TS2322: Type 'boolean' is not assignable to type 'string'.
src/api.ts(30,5): error TS2322: Type 'null' is not assignable to type 'object'.
";
        let result = filter_tsc_output(output);
        assert!(result.contains("Type 'string' is not assignable to type 'number'"));
        assert!(result.contains("Type 'boolean' is not assignable to type 'string'"));
        assert!(result.contains("Type 'null' is not assignable to type 'object'"));
        assert!(result.contains("L10:"));
        assert!(result.contains("L20:"));
        assert!(result.contains("L30:"));
    }

    #[test]
    fn test_continuation_lines_preserved_while_expected_type_dropped() {
        let output = "\
src/app.tsx(10,3): error TS2322: Type '{ children: Element; }' is not assignable to type 'Props'.
  Property 'children' does not exist on type 'Props'.
  The expected type comes from property 'children' which is declared here on type 'Props'
src/app.tsx(20,5): error TS2345: Argument of type 'number' is not assignable to parameter of type 'string'.
";
        let result = filter_tsc_output(output);
        assert!(result.contains("Property 'children' does not exist on type 'Props'"));
        assert!(!result.contains("The expected type comes from"));
        assert!(result.contains("L10:"));
        assert!(result.contains("L20:"));
    }

    #[test]
    fn test_no_file_limit() {
        let mut output = String::new();
        for i in 1..=15 {
            output.push_str(&format!(
                "src/file{}.ts({},1): error TS2322: Error in file {}.\n",
                i, i, i
            ));
        }
        let result = filter_tsc_output(&output);
        assert!(result.contains("15 errors in 15 files"));
        for i in 1..=15 {
            assert!(
                result.contains(&format!("file{}.ts", i)),
                "file{}.ts missing from output",
                i
            );
        }
    }

    #[test]
    fn test_filter_no_errors() {
        let output = "Found 0 errors. Watching for file changes.";
        let result = filter_tsc_output(output);
        assert!(result.contains("No errors found"));
    }

    #[test]
    fn test_filter_no_errors_with_ansi() {
        let output = "\x1b[32mFound 0 errors.\x1b[0m Watching for file changes.";
        let result = filter_tsc_output(output);
        assert!(result.contains("No errors found"));
    }

    #[test]
    fn test_empty_clean_tsc_noemit_stays_empty() {
        assert_eq!(filter_tsc_output_with_exit("", 0), "");
    }

    #[test]
    fn test_pnpm_typecheck_clean_run_collapses_boilerplate() {
        let raw = "\n> @acme/web@1.2.0 typecheck /project/apps/web\n> tsc --noEmit\n\n";
        let out = filter_tsc_output_with_exit(raw, 0);
        assert_eq!(out, "TypeScript: No errors found");
        assert!(estimate_tokens(&out) < estimate_tokens(raw));
    }

    #[test]
    fn test_pnpm_typecheck_real_fixture_groups_by_file_and_strips_noise() {
        let raw = include_str!("../../../tests/fixtures/pnpm_typecheck_errors_raw.txt");
        let out = filter_tsc_output_with_exit(raw, 2);

        assert!(
            out.contains("TypeScript: 8 errors in 3 files"),
            "got:\n{out}"
        );
        assert!(
            out.contains("Top codes: TS2322 (5x), TS2345 (2x), TS2339 (1x)"),
            "got:\n{out}"
        );
        // Sorted by error count descending: auth.ts (5) -> UserCard.ts (2) -> retry.ts (1)
        let auth_pos = out.find("src/api/auth.ts (5 errors)").expect("auth.ts");
        let card_pos = out
            .find("src/components/UserCard.ts (2 errors)")
            .expect("UserCard.ts");
        let retry_pos = out.find("src/utils/retry.ts (1 errors)").expect("retry.ts");
        assert!(auth_pos < card_pos && card_pos < retry_pos, "got:\n{out}");

        // Genuine continuation chain preserved on L18
        assert!(
            out.contains("Types of property 'tokenTtlSeconds' are incompatible."),
            "got:\n{out}"
        );
        // Redundant absolute prefix, pnpm lifecycle, pretty frames, expected-type, summary table,
        // ELIFECYCLE, and update box all stripped
        for noise in [
            "/project/apps/dashboard/",
            "> @acme/dashboard",
            "> tsc --noEmit",
            "const ttl: number",
            "The expected type comes from",
            "Found 8 errors",
            "Errors  Files",
            "ELIFECYCLE",
            "Update available",
        ] {
            assert!(!out.contains(noise), "leaked {noise:?} in:\n{out}");
        }

        let before = estimate_tokens(raw);
        let after = estimate_tokens(&out);
        let savings_pct = (1.0 - after as f64 / before as f64) * 100.0;
        assert!(
            savings_pct >= 60.0,
            "expected >= 60% token reduction on pnpm typecheck fixture, got {savings_pct:.1}% ({before} -> {after})"
        );
    }

    #[test]
    fn test_pnpm_typecheck_monorepo_fixture_preserves_package_paths() {
        let raw = include_str!("../../../tests/fixtures/pnpm_typecheck_monorepo_raw.txt");
        let out = filter_tsc_output_with_exit(raw, 2);

        assert!(
            out.contains("TypeScript: 4 errors in 2 files"),
            "got:\n{out}"
        );
        // Both workspace packages own a `src/index.ts`; package qualification keeps them distinct
        assert!(
            out.contains("apps/web/src/index.ts (2 errors)"),
            "got:\n{out}"
        );
        assert!(
            out.contains("packages/api/src/index.ts (2 errors)"),
            "got:\n{out}"
        );
        for noise in [
            "Scope: 4 of 4",
            "packages/shared",
            "packages/config",
            "Failed in 640ms",
        ] {
            assert!(!out.contains(noise), "leaked {noise:?} in:\n{out}");
        }

        let before = estimate_tokens(raw);
        let after = estimate_tokens(&out);
        let savings_pct = (1.0 - after as f64 / before as f64) * 100.0;
        assert!(
            savings_pct >= 40.0,
            "expected >= 40% token reduction on monorepo fixture, got {savings_pct:.1}% ({before} -> {after})"
        );
    }

    #[test]
    fn test_mixed_workspace_output_keeps_boxed_and_indented_failures() {
        let raw = "\
apps/web typecheck: src/index.ts(1,1): error TS2322: Type 'number' is not assignable to type 'string'.
packages/schema typecheck:   Schema validation could not read schema.json.
packages/codegen typecheck$ node check-generated.js
│ Error: generated files are out of date
└─ Failed in 1ms at /project/packages/codegen
";
        let out = filter_tsc_output_with_exit(raw, 1);

        assert!(out.contains("apps/web/src/index.ts (1 errors)"), "{out}");
        assert!(
            out.contains(
                "packages/schema typecheck:   Schema validation could not read schema.json."
            ),
            "{out}"
        );
        assert!(
            out.contains("packages/codegen: Error: generated files are out of date"),
            "{out}"
        );
    }

    #[test]
    fn test_tsc_noemit_plain_multi_fixture_token_savings() {
        let raw = include_str!("../../../tests/fixtures/tsc_noemit_plain_multi_raw.txt");
        let out = filter_tsc_output_with_exit(raw, 2);

        assert!(
            out.contains("TypeScript: 14 errors in 2 files"),
            "got:\n{out}"
        );
        assert!(
            out.contains("packages/billing/src/handlers/webhookProcessor.ts (7 errors)"),
            "got:\n{out}"
        );
        assert!(
            out.contains("packages/billing/src/services/invoiceGenerator.ts (7 errors)"),
            "got:\n{out}"
        );

        let before = estimate_tokens(raw);
        let after = estimate_tokens(&out);
        let savings_pct = (1.0 - after as f64 / before as f64) * 100.0;
        assert!(
            savings_pct >= 25.0,
            "expected >= 25% token reduction on plain tsc --noEmit fixture, got {savings_pct:.1}% ({before} -> {after})"
        );
    }

    #[test]
    fn test_cwd_absolute_prefix_stripped_to_relative() {
        let cwd = Path::new("/workspace/monorepo");
        let raw = "/workspace/monorepo/packages/core/src/index.ts(14,7): error TS2322: Type 'string' is not assignable to type 'number'.\n";
        let out = filter_tsc_output_with_cwd_and_exit(raw, Some(cwd), 2);
        assert!(
            out.contains("packages/core/src/index.ts (1 errors)"),
            "got:\n{out}"
        );
        assert!(!out.contains("/workspace/monorepo/"), "got:\n{out}");
    }

    #[test]
    fn test_mixed_global_and_file_errors() {
        let input = "\
error TS5023: Unknown compiler option 'foo'.
src/app.ts(1,7): error TS2322: Type 'string' is not assignable to type 'number'.
";
        let result = filter_tsc_output_with_exit(input, 2);
        assert!(result.contains("TS5023"), "got: {result}");
        assert!(result.contains("TS2322"), "got: {result}");
        assert!(result.contains("2 errors in 1 files"), "got: {result}");
    }

    #[test]
    fn test_pretty_global_error_strips_ansi() {
        let input = "\x1b[91merror\x1b[0m\x1b[90m TS5058: \x1b[0mThe specified path does not exist: 'nope.json'.";
        let result = filter_tsc_output_with_exit(input, 1);
        assert!(result.contains("TS5058"), "got: {result}");
        assert!(result.contains("1 errors"), "got: {result}");
        assert!(!result.contains("\x1b["), "got: {result}");
    }

    #[test]
    fn test_failed_unparsed_output_keeps_head_and_tail() {
        let padding = "x".repeat(30);
        let input: String = (1..=30)
            .map(|i| format!("junk line {i} {padding}\n"))
            .collect();
        let result = filter_tsc_output_with_exit(&input, 2);
        assert!(
            result.contains("compiler exited with code 2"),
            "got: {result}"
        );
        for i in 1..=5 {
            assert!(
                result.contains(&format!("junk line {i} {padding}\n")),
                "got: {result}"
            );
        }
        assert!(result.contains("... +20 more lines"), "got: {result}");
        for i in 26..=30 {
            assert!(
                result.contains(&format!("junk line {i} {padding}\n")),
                "got: {result}"
            );
        }
        assert!(
            !result.contains(&format!("junk line 6 {padding}\n")),
            "got: {result}"
        );
        assert!(
            !result.contains(&format!("junk line 25 {padding}\n")),
            "got: {result}"
        );
        assert_eq!(result.lines().count(), 1 + 5 + 1 + 5);
    }

    #[test]
    fn test_failed_unparsed_output_ignores_escape_only_lines() {
        let padding = "x".repeat(30);
        let mut input = "\x1b[0m\n\x1b[32m\x1b[0m\n\x1b[0m\n".to_string();
        for i in 1..=30 {
            input.push_str(&format!("real line {i} {padding}\n"));
        }

        let result = filter_tsc_output_with_exit(&input, 2);
        for i in 1..=5 {
            assert!(
                result.contains(&format!("real line {i} {padding}\n")),
                "got: {result}"
            );
        }
        assert!(result.contains("... +20 more lines"), "got: {result}");
        for i in 26..=30 {
            assert!(
                result.contains(&format!("real line {i} {padding}\n")),
                "got: {result}"
            );
        }
        assert!(!result.contains("\n\n"), "got: {result}");
        assert_eq!(result.lines().count(), 1 + 5 + 1 + 5);
    }

    #[test]
    fn test_failed_unparsed_output_under_tee_floor_is_complete() {
        let input: String = (1..=15).map(|i| format!("short {i}\n")).collect();
        let result = filter_tsc_output_with_exit(&input, 1);

        for i in 1..=15 {
            assert!(result.contains(&format!("short {i}\n")), "got: {result}");
        }
        assert!(!result.contains("... +"), "got: {result}");
    }

    #[test]
    fn test_failed_unparsed_output_keeps_full_lines() {
        // With tee disabled these lines are the only surviving copy of the
        // failure, so a width cut would destroy the cause (long option values,
        // type names, nested error messages).
        let long_line = "z".repeat(300);
        let padding = "x".repeat(30);
        let mut input = format!("{long_line}\n");
        for i in 1..=10 {
            input.push_str(&format!("padding line {i} {padding}\n"));
        }

        let result = filter_tsc_output_with_exit(&input, 1);
        let emitted_long_line = result.lines().nth(1).expect("long line should be emitted");
        assert_eq!(emitted_long_line, long_line, "got: {result}");
        assert!(!emitted_long_line.ends_with("..."), "got: {result}");
    }

    #[test]
    fn test_failed_without_project_keeps_cause() {
        let input = include_str!("../../../tests/fixtures/tsc_no_project_raw.txt");
        let result = filter_tsc_output_with_exit(input, 1);
        assert!(
            result.contains("compiler exited with code 1"),
            "got: {result}"
        );
        assert!(result.contains("Version 6.0.3"), "got: {result}");
        assert!(
            result.contains("tsc: The TypeScript Compiler"),
            "got: {result}"
        );
        assert!(result.contains("... +"), "got: {result}");
    }

    #[test]
    fn test_failed_unparsed_output_not_success() {
        let input = "\
\x1b[31mThis is not the tsc command you are looking for\x1b[0m
Use npm install typescript before using npx
";
        let result = filter_tsc_output_with_exit(input, 1);
        assert!(
            result.contains("compiler exited with code 1"),
            "got: {result}"
        );
        assert!(
            result.contains("This is not the tsc command you are looking for"),
            "got: {result}"
        );
        assert!(!result.contains("No errors found"), "got: {result}");
        assert!(!result.contains("\x1b["), "got: {result}");
    }

    #[test]
    fn test_passthrough_tsc_args_detection() {
        let check = |raw: &[&str]| {
            is_passthrough_tsc_args(&raw.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        assert!(!check(&[]));
        assert!(!check(&["--noEmit"]));
        assert!(!check(&["-p", "tsconfig.build.json", "--noEmit"]));
        assert!(check(&["--watch"]));
        assert!(check(&["-w"]));
        assert!(check(&["--noEmit", "--watch"]));
        assert!(check(&["--", "--watch"]));
        assert!(check(&["--showConfig"]));
        assert!(check(&["--listFiles"]));
        assert!(check(&["--listFilesOnly"]));
        assert!(check(&["--help"]));
        assert!(check(&["--version"]));
    }

    #[test]
    fn test_non_tsc_script_is_passed_through_not_reported_clean() {
        // `"typecheck": "pyright"`: the lifecycle header names the script, the
        // echo names the checker. RTK cannot read pyright's output, and claiming
        // "No errors found" for a clean run would hide the fact it never looked.
        let raw =
            "> app@1.0.0 typecheck /tmp/app\n> pyright\n0 errors, 0 warnings, 0 informations \n";
        let out = filter_tsc_output_with_exit(raw, 0);
        assert!(
            out.contains("> app@1.0.0 typecheck /tmp/app"),
            "got:\n{out}"
        );
        assert!(out.contains("> pyright"), "got:\n{out}");
        assert!(out.contains("0 errors, 0 warnings"), "got:\n{out}");
        assert!(!out.contains("No errors found"), "got:\n{out}");
    }

    #[test]
    fn test_failing_non_tsc_script_keeps_full_diagnostics() {
        let raw = include_str!("../../../tests/fixtures/pnpm_typecheck_pyright_raw.txt");
        let out = filter_tsc_output_with_exit(raw, 1);

        assert!(!out.contains("compiler exited"), "got:\n{out}");
        assert!(!out.contains("No errors found"), "got:\n{out}");
        // Every pyright line survives whole; the failure path used to cut at 120 chars.
        for line in raw.lines().filter(|line| !line.trim().is_empty()) {
            assert!(
                out.contains(line.trim()),
                "dropped or cut {line:?} in:\n{out}"
            );
        }
    }

    #[test]
    fn test_ansi_non_tsc_diagnostic_is_not_mistaken_for_tsc() {
        let raw = "> app@1.0.0 typecheck /tmp/app\n> pyright\n\x1b[31m/tmp/app/src/index.ts:4:18 - error: Argument of type \"str\" is not assignable to parameter \"count\" (reportArgumentType)\x1b[0m\n1 error, 0 warnings, 0 informations\n";
        let out = filter_tsc_output_with_exit(raw, 1);

        assert!(!out.contains("\x1b["), "got:\n{out}");
        assert!(out.contains("reportArgumentType"), "got:\n{out}");
        assert!(!out.contains("compiler exited"), "got:\n{out}");
    }

    #[test]
    fn test_exit_zero_warning_footer_is_not_collapsed_to_clean() {
        let out = filter_tsc_output_with_exit("Found 0 errors and 3 warnings.\n", 0);
        assert!(out.contains("3 warnings"), "got:\n{out}");
        assert!(!out.contains("No errors found"), "got:\n{out}");
    }

    #[test]
    fn test_exit_zero_warn_lines_survive_the_clean_footer() {
        let raw = "> @acme/web@1.2.0 typecheck /project/apps/web\n> tsc --noEmit\nFound 0 errors.\nWARN  deprecated glob@7.2.3: this library no longer supports\n";
        let out = filter_tsc_output_with_exit(raw, 0);

        assert!(out.contains("WARN  deprecated glob@7.2.3"), "got:\n{out}");
        assert!(!out.contains("No errors found"), "got:\n{out}");
    }

    #[test]
    fn test_pipe_filter_keeps_non_diagnostic_lines() {
        let raw =
            "> app@1.0.0 typecheck /tmp\n> tsc\nERR_PNPM_NO_SCRIPT  Missing script: typecheck\n";
        let out = filter_tsc_output(raw);

        assert!(out.contains("ERR_PNPM_NO_SCRIPT"), "got:\n{out}");
        assert!(out.contains("Missing script: typecheck"), "got:\n{out}");
        assert!(!out.contains("No errors found"), "got:\n{out}");
    }

    #[test]
    fn test_pipe_filter_mixed_failure_keeps_surrounding_lines() {
        let raw = include_str!("../../../tests/fixtures/pnpm_typecheck_mixed_failure_raw.txt");
        let out = filter_tsc_output(raw);

        assert!(
            out.contains("TypeScript: 6 errors in 2 files"),
            "got:\n{out}"
        );
        for line in [
            "sh: 1: rtk-fixture-codegen: not found",
            "ERR_PNPM_RECURSIVE_FAIL",
            "Summary: 3 fails, 0 passes",
        ] {
            assert!(out.contains(line), "dropped {line:?} in:\n{out}");
        }
        // Pretty source frames must not come back through the pipe path.
        assert!(
            !out.contains("const workspaceTypecheckValue"),
            "leaked pretty frame in:\n{out}"
        );
    }

    #[test]
    fn test_workspace_banner_script_command_selects_non_tsc() {
        // `pnpm -r typecheck` prints `<pkg> typecheck$ <command>`: the banner
        // itself says which checker runs, so pyright packages are not boilerplate.
        let raw = "Scope: 2 of 2 workspace projects\npackages/api typecheck$ pyright\npackages/api typecheck: 0 errors, 0 warnings, 0 informations\n";
        let out = filter_tsc_output_with_exit(raw, 0);

        assert!(
            out.contains("packages/api typecheck$ pyright"),
            "got:\n{out}"
        );
        assert!(out.contains("0 errors, 0 warnings"), "got:\n{out}");
        assert!(!out.contains("No errors found"), "got:\n{out}");
    }

    #[test]
    fn test_pretty_related_span_blank_keeps_indented_non_tsc_lines() {
        // A related span ends at a blank line; the indented stack trace and
        // post-check failure that follow are the only failure context and must
        // not be swallowed by the stale related-span flag.
        let raw = "\
src/index.ts:1:7 - error TS2322: Type 'string' is not assignable to type 'number'.

1 const x: number = \"hello\";
        ~

  src/index.ts:2:17
    2 interface Foo { a: number; b: string }
                    ~
    The expected type comes from property 'a' which is declared here on type 'Foo'

  at Object.<anonymous> (/app/scripts/check.js:10:5)
  FATAL: post-check step failed
";
        let out = filter_tsc_output_with_exit(raw, 2);

        assert!(
            out.contains("TypeScript: 1 errors in 1 files"),
            "got:\n{out}"
        );
        assert!(out.contains("TS2322"), "got:\n{out}");
        assert!(
            out.contains("at Object.<anonymous> (/app/scripts/check.js:10:5)"),
            "stack line swallowed, got:\n{out}"
        );
        assert!(
            out.contains("FATAL: post-check step failed"),
            "failure line swallowed, got:\n{out}"
        );
        assert!(!out.contains("The expected type comes from"), "got:\n{out}");
        assert!(!out.contains("interface Foo"), "got:\n{out}");
    }

    #[test]
    fn test_pretty_consecutive_related_spans_stay_stripped_across_blank_lines() {
        let raw = "\
src/index.ts:4:16 - error TS2322: Type 'number' is not assignable to type 'string'.

4 take({ a: \"x\", b: 1 });
               ~

  src/index.ts:2:17
    2 interface Foo { a: number; b: string }
                    ~
    The expected type comes from property 'a' which is declared here on type 'Foo'

  src/index.ts:2:28
    2 interface Foo { a: number; b: string }
                               ~
    The expected type comes from property 'b' which is declared here on type 'Foo'
";
        let out = filter_tsc_output_with_exit(raw, 2);

        assert!(
            out.contains("TypeScript: 1 errors in 1 files"),
            "got:\n{out}"
        );
        assert!(!out.contains("interface Foo"), "got:\n{out}");
        assert!(!out.contains("The expected type comes from"), "got:\n{out}");
    }

    #[test]
    fn test_tsc_script_command_ignores_arguments_and_command_chains() {
        for command in [
            "tsc --noEmit",
            "npx tsc -p .",
            "pnpm exec tsc --noEmit",
            "node ./node_modules/vue-tsc/bin/vue-tsc.js --noEmit",
            "tsc --noEmit && tsc -p tsconfig.build.json",
        ] {
            assert!(is_tsc_script_command(command), "expected tsc: {command}");
        }
        for command in [
            "pyright",
            "pyright src/tsc.py",
            "tsc --noEmit && pyright",
            "tsc --noEmit || pyright",
            "eslint .",
            "node ./scripts/tsc.py",
        ] {
            assert!(
                !is_tsc_script_command(command),
                "must not be treated as tsc: {command}"
            );
        }
    }

    #[test]
    fn test_tsc_family_binary_names_are_recognized() {
        for token in [
            "tsc",
            "tsgo",
            "tsc-watch",
            "vue-tsc",
            "./node_modules/.bin/vue-tsc",
            "node_modules\\.bin\\tsc.cmd",
            "vue-tsc.js",
            "vue-tsc.mjs",
        ] {
            assert!(is_tsc_binary(token), "expected tsc-family: {token}");
        }
        for token in [
            "pyright",
            "eslint",
            "typescript",
            "tsc.py",
            "src/tsc.py",
            "tsc.json",
        ] {
            assert!(!is_tsc_binary(token), "not a tsc binary: {token}");
        }
    }

    #[test]
    fn test_turbo_prefixed_non_tsc_echo_is_kept() {
        let raw = "@acme/py:typecheck: > pyright\n\
                   @acme/py:typecheck: 0 errors, 0 warnings, 0 informations\n";
        let out = filter_tsc_output_with_exit(raw, 0);

        assert!(out.contains("@acme/py:typecheck: > pyright"), "got:\n{out}");
        assert!(out.contains("0 errors, 0 warnings"), "got:\n{out}");
        assert!(!out.contains("No errors found"), "got:\n{out}");
    }

    #[test]
    fn test_prefixed_lifecycle_echo_marks_non_tsc_script() {
        // The lifecycle header and its echo are stripped by a pnpm workspace
        // prefix; the lookahead must unwrap that prefix before classifying.
        let raw = "\
apps/web typecheck: > @acme/web@1.0.0 typecheck /project/apps/web
apps/web typecheck: > pyright
apps/web typecheck: src/index.ts(1,1): error TS2322: Type 'number' is not assignable to type 'string'.
";
        let out = filter_tsc_output_with_exit(raw, 1);

        assert!(
            out.contains("TypeScript: 1 errors in 1 files"),
            "got:\n{out}"
        );
        assert!(
            out.contains("> @acme/web@1.0.0 typecheck /project/apps/web"),
            "non-tsc header lost, got:\n{out}"
        );
        assert!(out.contains("> pyright"), "got:\n{out}");
    }

    #[test]
    fn test_prefixed_lifecycle_tsc_echo_does_not_leak() {
        let raw = "\
apps/web typecheck: > @acme/web@1.0.0 typecheck /project/apps/web
apps/web typecheck: > tsc --noEmit
";
        let out = filter_tsc_output_with_exit(raw, 0);

        assert_eq!(out, "TypeScript: No errors found", "got:\n{out}");
    }

    #[test]
    fn test_long_diagnostic_message_is_shown_whole() {
        let message = "Type 'VeryLongSourceTypeName' is not assignable to type \
                       'EvenLongerTargetTypeName' because property \
                       'someVeryLongPropertyName' is missing in the target type, \
                       and the source declares it on every one of its members.";
        let raw = format!("src/app.ts(10,3): error TS2322: {message}\n");
        let out = filter_tsc_output_with_exit(&raw, 2);

        assert!(out.contains(message), "message was cut, got:\n{out}");
        assert!(
            !out.contains("..."),
            "truncation marker leaked, got:\n{out}"
        );
    }

    #[test]
    fn test_pipe_filter_non_tsc_script_passes_raw_output() {
        let raw = "\
Scope: 1 of 1 workspace projects
packages/api typecheck$ pyright
packages/api typecheck: 0 errors, 0 warnings, 0 informations
";
        let out = filter_tsc_output(raw);

        assert_eq!(out, raw.trim_end_matches('\n'), "got:\n{out}");
        assert!(!out.contains("No errors found"), "got:\n{out}");
    }

    #[test]
    fn test_exit_zero_zero_warning_footer_stays_clean() {
        let out = filter_tsc_output_with_exit("Found 0 errors and 0 warnings.\n", 0);

        assert_eq!(out, "TypeScript: No errors found", "got:\n{out}");
    }

    #[test]
    fn test_exit_zero_comma_warning_footer_is_not_collapsed_to_clean() {
        let out = filter_tsc_output_with_exit("Found 0 errors, 3 warnings.\n", 0);

        assert!(out.contains("3 warnings"), "got:\n{out}");
        assert!(!out.contains("No errors found"), "got:\n{out}");
    }
}
