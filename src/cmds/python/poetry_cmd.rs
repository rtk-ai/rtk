//! Filters `poetry run` output while preserving poetry-managed environment semantics.
//!
//! `poetry run` executes arbitrary programs, so on success its stdout and stderr are
//! written back as raw bytes, each to its own stream: filtering or merging them would
//! corrupt data a caller is piping to another program. On failure, diagnostics are
//! extracted from the merged output.

use crate::core::shell::{display_args, with_args};
use crate::core::tracking;
use crate::core::truncate::CAP_WARNINGS;
use crate::core::utils::{exit_code_from_status, resolved_command, strip_ansi, truncate};
use anyhow::{Context, Result};
use regex::Regex;
use std::io::{self, Write};
use std::process::Stdio;
use std::sync::LazyLock;

static PYTHON_FRAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^\s*File ".*", line \d+.*$"#).unwrap());
static PYTHON_EXCEPTION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*[A-Za-z_][A-Za-z0-9_.]*(?:Error|Exception):").unwrap());
static JS_FRAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*at .+:\d+:\d+.*$").unwrap());
static ERROR_START_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        Regex::new(r"(?i)\berror\b").unwrap(),
        Regex::new(r"(?i)\bfailed\b").unwrap(),
        Regex::new(r"(?i)\bfailure\b").unwrap(),
        Regex::new(r"(?i)\bexception\b").unwrap(),
        Regex::new(r"(?i)\bpanic\b").unwrap(),
        Regex::new(r"(?i)\bwarn(?:ing)?\b").unwrap(),
        Regex::new(r"(?i)\bassert(?:ion)?\b").unwrap(),
        Regex::new(r"^\s*FAILED\b").unwrap(),
        Regex::new(r"^\s*ERROR\b").unwrap(),
        Regex::new(r"^\s*E\s+").unwrap(),
        Regex::new(r"^\s*Caused by:").unwrap(),
        Regex::new(r"^\s*note:").unwrap(),
        Regex::new(r"^\s*help:").unwrap(),
    ]
});

const MAX_TRACEBACK_FRAMES: usize = CAP_WARNINGS;
const MAX_ERROR_CONTINUATION_LINES: usize = CAP_WARNINGS;
const MAX_FALLBACK_TAIL_LINES: usize = CAP_WARNINGS;

/// True for `poetry run ...`; every other subcommand is left to the raw-exec fallback.
pub fn handles(args: &[String]) -> bool {
    args.first().map(String::as_str) == Some("run")
}

fn runs_unfiltered(args: &[String]) -> bool {
    args.first().map(String::as_str) != Some("run")
        || crate::core::runner::requests_help_args("poetry", args)
}

pub fn run(args: &[String], verbose: u8) -> Result<i32> {
    let timer = tracking::TimedExecution::start();
    let args_display = display_args(args);
    let original_cmd = with_args("poetry", &args_display);
    let rtk_cmd = with_args("rtk poetry", &args_display);

    let mut cmd = resolved_command("poetry");
    cmd.args(args);

    if verbose > 0 {
        eprintln!("Running: {}", original_cmd);
    }

    if runs_unfiltered(args) {
        let status = cmd.status().context("Failed to run poetry")?;
        timer.track_passthrough(&original_cmd, &tracking::passthrough_label(&original_cmd));
        return Ok(exit_code_from_status(&status, "poetry"));
    }

    cmd.stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = cmd.output().context("Failed to run poetry")?;

    if output.status.success() {
        write_passthrough_bytes(&output.stdout, &mut io::stdout());
        write_passthrough_bytes(&output.stderr, &mut io::stderr());
        timer.track_passthrough(&original_cmd, &tracking::passthrough_label(&original_cmd));
        return Ok(exit_code_from_status(&output.status, "poetry"));
    }

    let raw = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let filtered = filter_failed_run(&raw);
    let shown = crate::core::runner::print_with_hint(&filtered, &raw, &raw, "poetry", 1);
    timer.track(&original_cmd, &rtk_cmd, &raw, &shown);

    Ok(exit_code_from_status(&output.status, "poetry"))
}

fn write_passthrough_bytes(bytes: &[u8], sink: &mut impl Write) {
    if let Err(err) = sink.write_all(bytes).and_then(|()| sink.flush())
        && err.kind() != io::ErrorKind::BrokenPipe
    {
        eprintln!("rtk: failed to write poetry output: {err}");
    }
}

fn filter_failed_run(output: &str) -> String {
    // On failure the streams are scanned merged: a Python traceback interleaves
    // stdout and stderr, and splitting it would break frame ordering.
    let clean = strip_ansi(output);
    let extracted = extract_diagnostics(&clean);
    if !extracted.is_empty() {
        return extracted;
    }

    let tail: Vec<String> = clean
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| truncate(line, 200))
        .collect();

    // The exit code already carries the failure; restating it would only add
    // tokens, so the command's own message is returned untouched.
    let skip = tail.len().saturating_sub(MAX_FALLBACK_TAIL_LINES);
    tail[skip..].join("\n")
}

/// Expects ANSI-stripped input.
fn extract_diagnostics(clean: &str) -> String {
    let lines: Vec<&str> = clean.lines().collect();
    let mut selected: Vec<String> = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        if is_traceback_start(trimmed) {
            let (block, next_idx) = collect_traceback_block(&lines, i);
            selected.extend(block);
            selected.push(String::new());
            i = next_idx;
            continue;
        }

        if is_error_start(trimmed) {
            let (block, next_idx) = collect_error_block(&lines, i);
            selected.extend(block);
            selected.push(String::new());
            i = next_idx;
            continue;
        }

        i += 1;
    }

    selected.join("\n").trim().to_string()
}

fn collect_traceback_block(lines: &[&str], start_idx: usize) -> (Vec<String>, usize) {
    let mut block = vec![lines[start_idx].trim().to_string()];
    let mut frames = Vec::new();
    let mut tail = Vec::new();
    let mut idx = start_idx + 1;

    while idx < lines.len() {
        let trimmed = lines[idx].trim();
        if trimmed.is_empty() {
            break;
        }

        if PYTHON_FRAME_RE.is_match(trimmed) {
            frames.push(truncate(trimmed, 160));
        } else {
            tail.push(truncate(trimmed, 200));
        }

        idx += 1;
    }

    block.extend(frames.iter().take(MAX_TRACEBACK_FRAMES).cloned());
    if frames.len() > MAX_TRACEBACK_FRAMES {
        block.push(format!(
            "... +{} more frames",
            frames.len() - MAX_TRACEBACK_FRAMES
        ));
        let full_traceback = lines[start_idx..idx].join("\n");
        if let Some(hint) = crate::core::tee::force_tee_hint(&full_traceback, "poetry-traceback") {
            block.push(format!("  {hint}"));
        }
    }

    let tail_lines = tail
        .into_iter()
        .rev()
        .take(2)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>();
    block.extend(tail_lines);

    (dedupe_preserving_order(block), idx)
}

fn collect_error_block(lines: &[&str], start_idx: usize) -> (Vec<String>, usize) {
    let mut block = vec![truncate(lines[start_idx].trim(), 200)];
    let mut continuation_count = 0;
    let mut idx = start_idx + 1;

    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();

        if trimmed.is_empty() || !is_error_continuation(line) {
            break;
        }

        continuation_count += 1;
        if continuation_count <= MAX_ERROR_CONTINUATION_LINES {
            block.push(truncate(trimmed, 200));
        }

        idx += 1;
    }

    if continuation_count > MAX_ERROR_CONTINUATION_LINES {
        block.push(format!(
            "... +{} more lines",
            continuation_count - MAX_ERROR_CONTINUATION_LINES
        ));
        let full_block = lines[start_idx..idx].join("\n");
        if let Some(hint) = crate::core::tee::force_tee_hint(&full_block, "poetry-error-block") {
            block.push(format!("  {hint}"));
        }
    }

    (dedupe_preserving_order(block), idx)
}

fn dedupe_preserving_order(lines: Vec<String>) -> Vec<String> {
    let mut deduped = Vec::new();
    for line in lines {
        if deduped.last() != Some(&line) {
            deduped.push(line);
        }
    }
    deduped
}

fn is_traceback_start(line: &str) -> bool {
    line.starts_with("Traceback ")
}

fn is_error_start(line: &str) -> bool {
    if is_traceback_start(line)
        || PYTHON_FRAME_RE.is_match(line)
        || PYTHON_EXCEPTION_RE.is_match(line)
        || JS_FRAME_RE.is_match(line)
    {
        return true;
    }

    if line.contains("No module named ") {
        return true;
    }

    ERROR_START_PATTERNS
        .iter()
        .any(|pattern| pattern.is_match(line))
}

fn is_error_continuation(line: &str) -> bool {
    let trimmed = line.trim();
    line.starts_with(' ')
        || line.starts_with('\t')
        || trimmed.starts_with('>')
        || trimmed.starts_with('|')
        || trimmed.starts_with("During handling of the above exception")
        || trimmed.starts_with("The above exception")
        || trimmed.starts_with("Caused by:")
        || trimmed.starts_with("note:")
        || trimmed.starts_with("help:")
        || PYTHON_FRAME_RE.is_match(trimmed)
        || PYTHON_EXCEPTION_RE.is_match(trimmed)
        || JS_FRAME_RE.is_match(trimmed)
}

#[cfg(test)]
mod tests {
    #[test]
    fn poetry_routes_a_usage_request_to_the_unfiltered_path() {
        let owned = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(super::runs_unfiltered(&owned(&["run", "--help"])));
        assert!(super::runs_unfiltered(&owned(&["run", "-h"])));
        assert!(super::runs_unfiltered(&owned(&[
            "run", "--", "pytest", "--help"
        ])));
        assert!(super::runs_unfiltered(&owned(&["pip", "list"])));
        assert!(!super::runs_unfiltered(&owned(&["run", "pytest"])));
        assert!(!super::runs_unfiltered(&owned(&["run", "pytest", "-q"])));
    }

    use super::{MAX_TRACEBACK_FRAMES, filter_failed_run};
    use crate::core::utils::count_tokens;

    #[test]
    fn test_filter_failed_run_truncates_python_tracebacks() {
        let output = r#"
Traceback (most recent call last):
  File "/tmp/project/main.py", line 10, in <module>
    run()
  File "/tmp/project/app.py", line 22, in run
    inner()
  File "/tmp/project/lib.py", line 33, in inner
    boom()
  File "/tmp/project/helpers.py", line 44, in boom
    raise RuntimeError("kaboom")
RuntimeError: kaboom
"#;

        let result = filter_failed_run(output);
        assert!(result.contains("Traceback (most recent call last):"));
        assert!(result.contains(r#"File "/tmp/project/main.py", line 10, in <module>"#));
        assert!(result.contains("RuntimeError: kaboom"));
        assert!(!result.contains("run()"));
    }

    #[test]
    fn test_filter_failed_run_truncates_many_python_frames() {
        let mut output = String::from("Traceback (most recent call last):\n");
        for i in 0..(MAX_TRACEBACK_FRAMES + 2) {
            output.push_str(&format!(
                "  File \"/tmp/project/module_{i}.py\", line {i}, in call_{i}\n"
            ));
            output.push_str("    call_next()\n");
        }
        output.push_str("RuntimeError: kaboom\n");

        let result = filter_failed_run(&output);
        assert!(result.contains("Traceback (most recent call last):"));
        assert!(result.contains("... +2 more frames"));
    }

    #[test]
    fn test_filter_failed_run_keeps_failure_summary_lines() {
        let output = r#"
Resolved 8 packages in 30ms
============================= test session starts =============================
FAILED tests/test_api.py::test_healthcheck - AssertionError: expected 200
1 failed, 12 passed in 0.31s
"#;

        let result = filter_failed_run(output);
        assert!(result.contains("FAILED tests/test_api.py::test_healthcheck"));
        assert!(result.contains("1 failed, 12 passed in 0.31s"));
        assert!(!result.contains("Resolved 8 packages"));
    }

    #[test]
    fn test_filter_failed_run_returns_message_without_added_marker() {
        // The exit code is propagated, so the filter must not restate it.
        let output = "sync aborted by signal";
        let result = filter_failed_run(output);

        assert_eq!(result, "sync aborted by signal");
    }

    #[test]
    fn test_filter_failed_run_silent_failure_emits_nothing() {
        assert_eq!(filter_failed_run(""), "");
    }

    #[test]
    fn test_filter_failed_run_pytest_fixture_token_savings() {
        let input = include_str!("../../../tests/fixtures/poetry_run_pytest_failure.txt");
        let output = filter_failed_run(input);
        let input_tokens = count_tokens(input);
        let output_tokens = count_tokens(&output);
        let savings = 100.0 - (output_tokens as f64 / input_tokens as f64 * 100.0);

        assert!(
            savings >= 70.0,
            "poetry run pytest: expected >=70% savings, got {:.1}% ({} -> {} tokens)",
            savings,
            input_tokens,
            output_tokens
        );
        assert!(output.contains("FAILED tests/test_users.py::test_normalize_user_rejects_empty"));
        assert!(output.contains("1 failed, 1 passed"));
        assert!(!output.contains("Downloading cpython"));
    }
}
