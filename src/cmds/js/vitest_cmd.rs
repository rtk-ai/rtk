//! Filters Vitest test output to show only failures.

use anyhow::{Context, Result};
use regex::Regex;
use serde::Deserialize;
use std::borrow::Cow;
use std::path::Path;
use std::sync::LazyLock;

use crate::core::arg_tokenizer;
use crate::core::stream::{CaptureResult, exec_capture};
use crate::core::tracking;
use crate::core::utils::{package_manager_exec, strip_ansi};
use crate::parser::{
    FormatMode, OutputParser, ParseResult, TestFailure, TestResult, TokenFormatter,
    emit_degradation_warning, emit_passthrough_warning, extract_json_object, truncate_output,
    truncate_passthrough,
};

/// Vitest JSON output structures (tool-specific format)
#[derive(Debug, Deserialize)]
struct VitestJsonOutput {
    #[serde(rename = "testResults")]
    test_results: Vec<VitestTestFile>,
    #[serde(rename = "numTotalTests")]
    num_total_tests: usize,
    #[serde(rename = "numPassedTests")]
    num_passed_tests: usize,
    #[serde(rename = "numFailedTests")]
    num_failed_tests: usize,
    #[serde(rename = "numPendingTests", default)]
    num_pending_tests: usize,
}

#[derive(Debug, Deserialize)]
struct VitestTestFile {
    name: String,
    #[serde(default)]
    status: serde_json::Value,
    #[serde(default)]
    message: serde_json::Value,
    #[serde(rename = "assertionResults")]
    assertion_results: Vec<VitestTest>,
}

#[derive(Debug, Deserialize)]
struct VitestTest {
    #[serde(rename = "fullName")]
    full_name: String,
    status: String,
    #[serde(rename = "failureMessages")]
    failure_messages: Vec<String>,
}

/// Parser for Vitest JSON output
pub struct VitestParser;

impl OutputParser for VitestParser {
    type Output = TestResult;

    fn parse(input: &str) -> ParseResult<TestResult> {
        // Tier 1: Try JSON parsing (with extraction fallback for pnpm/dotenv prefixes)
        let json_result = serde_json::from_str::<VitestJsonOutput>(input).or_else(|first_err| {
            // Fallback: Try extracting JSON object from prefixed output
            if let Some(extracted) = extract_json_object(input) {
                serde_json::from_str::<VitestJsonOutput>(extracted)
            } else {
                Err(first_err)
            }
        });

        match json_result {
            Ok(json) => {
                let failures = extract_failures_from_json(&json);

                let result = TestResult {
                    total: json.num_total_tests,
                    passed: json.num_passed_tests,
                    failed: json.num_failed_tests,
                    skipped: json.num_pending_tests,
                    duration_ms: None,
                    failures,
                };

                ParseResult::Full(result)
            }
            Err(e) => {
                // Tier 2: Try regex extraction (only fires if user overrides --reporter flag)
                match extract_stats_regex(input) {
                    Some(result) => {
                        ParseResult::Degraded(result, vec![format!("JSON parse failed: {}", e)])
                    }
                    None => {
                        // Tier 3: Passthrough
                        ParseResult::Passthrough(truncate_passthrough(input))
                    }
                }
            }
        }
    }
}

/// Extract failures from JSON structure
fn extract_failures_from_json(json: &VitestJsonOutput) -> Vec<TestFailure> {
    let mut failures = Vec::new();

    for file in &json.test_results {
        let reported = failures.len();
        for test in &file.assertion_results {
            if test.status == "failed" {
                let error_message = test
                    .failure_messages
                    .iter()
                    .map(|message| without_dependency_frames(message))
                    .collect::<Vec<_>>()
                    .join("\n");
                failures.push(TestFailure {
                    test_name: test.full_name.clone(),
                    file_path: file.name.clone(),
                    error_message,
                    stack_trace: None,
                });
            }
        }
        let file_error = file.message.as_str().filter(|m| !m.trim().is_empty());
        if let Some(message) = file_error
            && failures.len() == reported
            && file.status.as_str() == Some("failed")
        {
            failures.push(TestFailure {
                test_name: file.name.clone(),
                file_path: file.name.clone(),
                error_message: without_dependency_frames(message),
                stack_trace: None,
            });
        }
    }

    failures
}

fn without_dependency_frames(message: &str) -> String {
    let is_frame =
        |line: &str| line.starts_with(char::is_whitespace) && line.trim_start().starts_with("at ");
    let from_dependency = |line: &str| {
        line.contains("node_modules")
            || line.contains("node:internal")
            || line.trim_end().ends_with("(<anonymous>)")
    };
    if !message
        .lines()
        .any(|line| is_frame(line) && from_dependency(line))
    {
        return message.to_string();
    }
    let mut keep_one_dependency_frame = !message
        .lines()
        .any(|line| is_frame(line) && !from_dependency(line));
    message
        .lines()
        .filter(|line| {
            if !(is_frame(line) && from_dependency(line)) {
                return true;
            }
            std::mem::take(&mut keep_one_dependency_frame)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Tier 2: Extract test statistics using regex (degraded mode)
fn extract_stats_regex(output: &str) -> Option<TestResult> {
    static TESTS_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"Tests\s+(?:(\d+)\s+failed\s+\|\s+)?(\d+)\s+passed").unwrap());
    static DURATION_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"Duration\s+([\d.]+)(ms|s)").unwrap());

    let clean_output = strip_ansi(output);

    let mut passed = 0;
    let mut failed = 0;
    let mut total = 0;

    // Parse test counts
    if let Some(caps) = TESTS_RE.captures(&clean_output) {
        if let Some(fail_str) = caps.get(1) {
            failed = fail_str.as_str().parse().unwrap_or(0);
        }
        if let Some(pass_str) = caps.get(2) {
            passed = pass_str.as_str().parse().unwrap_or(0);
        }
        total = passed + failed;
    }

    // Parse duration
    let duration_ms = DURATION_RE.captures(&clean_output).and_then(|caps| {
        let value: f64 = caps[1].parse().ok()?;
        let unit = &caps[2];
        Some(if unit == "ms" {
            value as u64
        } else {
            (value * 1000.0) as u64
        })
    });

    // Only return if we found valid data
    if total > 0 {
        Some(TestResult {
            total,
            passed,
            failed,
            skipped: 0,
            duration_ms,
            failures: extract_failures_regex(&clean_output),
        })
    } else {
        None
    }
}

/// Extract failures using regex
fn extract_failures_regex(output: &str) -> Vec<TestFailure> {
    let mut failures = Vec::new();
    let lines: Vec<&str> = output.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        if line.contains("[x]") || line.contains("FAIL") {
            let mut error_lines = vec![line.to_string()];
            i += 1;

            // Collect subsequent indented lines
            while i < lines.len() && lines[i].starts_with("  ") {
                error_lines.push(lines[i].trim().to_string());
                i += 1;
            }

            if !error_lines.is_empty() {
                failures.push(TestFailure {
                    test_name: error_lines[0].clone(),
                    file_path: String::new(),
                    error_message: error_lines[1..].join("\n"),
                    stack_trace: None,
                });
            }
        } else {
            i += 1;
        }
    }

    failures
}

pub fn run_vitest(args: &[String], verbose: u8) -> Result<i32> {
    run_framework_test(vitest_invocation(args), verbose)
}

pub fn run_jest(args: &[String], verbose: u8) -> Result<i32> {
    run_framework_test(jest_invocation(args), verbose)
}

/// What `rtk vitest` or `rtk jest` spawns: the tool, the arguments it gets,
/// and whether the user's own reporter output is shown instead of parsed.
struct TestInvocation {
    framework: &'static str,
    args: Vec<String>,
    passthrough: bool,
}

fn vitest_invocation(args: &[String]) -> TestInvocation {
    let passthrough = has_explicit_vitest_reporter(args);
    let mut effective = vec!["run".to_string()];

    if !passthrough {
        // The JSON report feeds the parser. The default reporter prints what the
        // user would have seen without rtk, so keep both for the savings baseline.
        effective.push("--reporter=json".to_string());
        effective.push("--reporter=default".to_string());
    }

    for arg in args {
        if should_skip_vitest_arg(arg) {
            continue;
        }
        effective.push(arg.clone());
    }

    TestInvocation {
        framework: "vitest",
        args: effective,
        passthrough,
    }
}

fn jest_invocation(args: &[String]) -> TestInvocation {
    // jest has no `run` subcommand and would read a leading `run` as a path
    // pattern; rtk drops it by the same convention as the `jest run` rewrite
    // rule. A later `run` is forwarded: a flag value (`-t run`) or a pattern.
    let args = match args.split_first() {
        Some((first, rest)) if first == "run" => rest,
        _ => args,
    };
    let mut effective = vec![
        // Force non-watch mode
        "--no-watch".to_string(),
        // Enable JSON structured output
        "--json".to_string(),
    ];
    effective.extend(
        args.iter()
            .filter(|arg| !should_skip_jest_arg(arg))
            .cloned(),
    );
    TestInvocation {
        framework: "jest",
        args: effective,
        passthrough: false,
    }
}

fn should_skip_jest_arg(arg: &str) -> bool {
    arg.starts_with("--json") || arg.starts_with("--reporter") || arg.starts_with("--watch")
}

fn run_framework_test(invocation: TestInvocation, verbose: u8) -> Result<i32> {
    let timer = tracking::TimedExecution::start();
    let framework = invocation.framework;
    let mut cmd = package_manager_exec(framework);
    cmd.args(&invocation.args);

    let result = exec_capture(&mut cmd).context(format!("Failed to run {}", framework))?;
    Ok(finish_framework_test(&invocation, verbose, result, &timer))
}

fn finish_framework_test(
    invocation: &TestInvocation,
    verbose: u8,
    result: CaptureResult,
    timer: &tracking::TimedExecution,
) -> i32 {
    let framework = invocation.framework;
    let (stdout, report) = if invocation.passthrough {
        (Cow::Borrowed(result.stdout.as_str()), None)
    } else {
        report_named_in(&result.stdout)
    };
    let raw = raw_output(&stdout, &result.stderr, report.as_deref());
    let baseline = tracking_baseline(
        framework,
        invocation.passthrough,
        &stdout,
        &result.stderr,
        report.as_deref(),
    );

    let mut filtered = format_test_output(
        framework,
        report.as_deref(),
        &stdout,
        &raw,
        invocation.passthrough,
        verbose,
    );
    if !invocation.passthrough
        && !filtered.is_parse_failure
        && let Some(coverage) = coverage_report(&stdout, &result.stderr)
    {
        filtered.text = format!("{}\n\n{}", filtered.text.trim_end(), coverage);
    }
    let tee_label = format!("{}_run", framework);

    let rendered = render_test_output(&filtered, &raw, &tee_label, result.exit_code);
    let shown = crate::core::runner::emit_guarded(&rendered, None, &raw);

    let cmd_label = format!("{} run", framework);
    if filtered.is_parse_failure {
        // Genuine Tier-3 parse failure — not token savings — record it as
        // such instead of feeding it into the savings timer.
        tracking::record_parse_failure_silent(
            &cmd_label,
            "All parsing tiers failed",
            !shown.trim().is_empty(),
        );
        timer.track_passthrough(&cmd_label, &tracking::passthrough_label(&cmd_label));
    } else {
        timer.track(
            cmd_label.as_str(),
            format!("rtk {} run", framework).as_str(),
            &baseline,
            &shown,
        );
    }

    if result.success() {
        0
    } else {
        result.exit_code
    }
}

struct FormattedTestOutput {
    text: String,
    truncated: bool,
    is_parse_failure: bool,
}

impl FormattedTestOutput {
    fn new(text: String) -> Self {
        Self {
            text,
            truncated: false,
            is_parse_failure: false,
        }
    }

    fn truncated(text: String) -> Self {
        Self {
            text,
            truncated: true,
            is_parse_failure: false,
        }
    }

    /// Marks this output as originating from a genuine Tier-3 parse failure
    /// (all parsing tiers failed), as opposed to an explicit user-requested
    /// passthrough (e.g. `--reporter=verbose`) which is not a failure.
    fn parse_failure(mut self) -> Self {
        self.is_parse_failure = true;
        self
    }
}

fn read_report(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let report = String::from_utf8_lossy(&bytes);
    (!report.trim().is_empty()).then(|| report.into_owned())
}

fn report_named_in(stdout: &str) -> (Cow<'_, str>, Option<String>) {
    const NOTICE: &str = "JSON report written to ";
    let Some(notice) = stdout
        .lines()
        .rev()
        .map(|line| line.trim_end_matches('\r'))
        .find(|line| line.starts_with(NOTICE))
    else {
        return (Cow::Borrowed(stdout), None);
    };
    let report = read_report(Path::new(&notice[NOTICE.len()..]))
        .filter(|report| serde_json::from_str::<VitestJsonOutput>(report).is_ok());
    let Some(report) = report else {
        return (Cow::Borrowed(stdout), None);
    };
    let stdout = stdout
        .split_inclusive('\n')
        .filter(|line| line.trim_end_matches(['\r', '\n']) != notice)
        .collect();
    (Cow::Owned(stdout), Some(report))
}

fn coverage_report(stdout: &str, stderr: &str) -> Option<String> {
    let stdout = strip_ansi(stdout);
    let stderr = strip_ansi(stderr);
    let table = stdout
        .rfind("% Coverage report from ")
        .map(|start| {
            stdout[start..]
                .lines()
                .take_while(|line| !line.trim_start().starts_with('{'))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let threshold_errors = stderr
        .lines()
        .filter(|line| line.starts_with("ERROR: Coverage for "))
        .collect::<Vec<_>>()
        .join("\n");
    let report = [table.trim(), threshold_errors.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    (!report.is_empty()).then_some(report)
}

fn raw_output(stdout: &str, stderr: &str, report: Option<&str>) -> String {
    let combined = format!("{}{}", stdout, stderr);
    match report {
        Some(report) if combined.trim().is_empty() => report.to_string(),
        Some(report) => format!("{}\n{}", combined.trim_end(), report),
        None => combined,
    }
}

/// Remove the JSON report older Vitest versions print inline in their stdout,
/// keeping the default reporter's visible output. If the JSON is all there is,
/// there is no reporter output to recover, so leave it as the fallback baseline.
fn without_inline_vitest_report(stdout: &str) -> Cow<'_, str> {
    let Some(report) = extract_json_object(stdout) else {
        return Cow::Borrowed(stdout);
    };
    let visible = stdout.replacen(report, "", 1);
    if visible.trim().is_empty() {
        Cow::Borrowed(stdout)
    } else {
        Cow::Owned(visible)
    }
}

/// What the user would have read without rtk: the tool's visible output,
/// without the machine report rtk injected for parsing. Vitest 5 writes that
/// report to a file and names it on stdout; older Vitest versions print it
/// inline, between the default reporter's lines.
fn tracking_baseline(
    framework: &str,
    passthrough: bool,
    stdout: &str,
    stderr: &str,
    report: Option<&str>,
) -> String {
    let visible_stdout = if framework == "vitest" && !passthrough && report.is_none() {
        without_inline_vitest_report(stdout)
    } else {
        Cow::Borrowed(stdout)
    };
    raw_output(visible_stdout.as_ref(), stderr, None)
}

fn has_explicit_vitest_reporter(args: &[String]) -> bool {
    let tokens = arg_tokenizer::tokenize(args);
    arg_tokenizer::before_dashdash(&tokens)
        .iter()
        .any(|token| token.kind == arg_tokenizer::TokenKind::Long && token.text == "reporter")
}

fn should_skip_vitest_arg(arg: &str) -> bool {
    arg == "run" || arg.starts_with("--json") || arg.starts_with("--watch")
}

fn format_test_output(
    framework: &str,
    report: Option<&str>,
    stdout: &str,
    combined: &str,
    passthrough_requested: bool,
    verbose: u8,
) -> FormattedTestOutput {
    if passthrough_requested {
        return format_passthrough_output(combined);
    }

    let parse_result = VitestParser::parse(report.unwrap_or(stdout));
    let mode = FormatMode::from_verbosity(verbose);
    match parse_result {
        ParseResult::Full(data) => {
            if verbose > 0 {
                eprintln!("{} run (Tier 1: Full JSON parse)", framework);
            }
            FormattedTestOutput::new(data.format(mode))
        }
        ParseResult::Degraded(data, warnings) => {
            if verbose > 0 {
                emit_degradation_warning(framework, &warnings.join(", "));
            }
            FormattedTestOutput::new(data.format(mode))
        }
        ParseResult::Passthrough(_) => {
            emit_passthrough_warning(framework, "All parsing tiers failed");
            // Build from the combined stdout+stderr, not stdout alone —
            // otherwise a stderr-only failure (empty/near-empty stdout)
            // produces no visible output at all.
            format_passthrough_output(combined).parse_failure()
        }
    }
}

fn format_passthrough_output(raw: &str) -> FormattedTestOutput {
    let max_chars = crate::core::config::limits().passthrough_max_chars;
    format_passthrough_output_with_limit(raw, max_chars)
}

fn format_passthrough_output_with_limit(raw: &str, max_chars: usize) -> FormattedTestOutput {
    let text = truncate_output(raw, max_chars);

    if raw.chars().count() > max_chars {
        FormattedTestOutput::truncated(text)
    } else {
        FormattedTestOutput::new(text)
    }
}

fn render_test_output(
    filtered: &FormattedTestOutput,
    raw: &str,
    tee_label: &str,
    exit_code: i32,
) -> String {
    render_test_output_with_hints(
        filtered,
        raw,
        tee_label,
        exit_code,
        crate::core::tee::force_tee_hint,
        crate::core::tee::tee_and_hint,
    )
}

fn render_test_output_with_hints<F, T>(
    filtered: &FormattedTestOutput,
    raw: &str,
    tee_label: &str,
    exit_code: i32,
    force_hint: F,
    tee_hint: T,
) -> String
where
    F: FnOnce(&str, &str) -> Option<String>,
    T: FnOnce(&str, &str, i32) -> Option<String>,
{
    let hint = if filtered.truncated {
        force_hint(raw, tee_label)
    } else {
        tee_hint(raw, tee_label, exit_code)
    };

    crate::core::runner::with_hint(&filtered.text, hint.as_deref()).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    fn finish_and_read_tracked(
        invocation: &TestInvocation,
        stdout: &str,
        stderr: &str,
        exit_code: i32,
    ) -> (i64, i64) {
        use crate::core::stream::CaptureResult;
        use crate::core::user_env;

        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("history.db");
        user_env::with_vars(&[("RTK_RECALL", Some("0"))], || {
            user_env::with_path("RTK_DB_PATH", Some(&db_path), || {
                let timer = tracking::TimedExecution::start();
                let result = CaptureResult {
                    stdout: stdout.to_string(),
                    stderr: stderr.to_string(),
                    exit_code,
                };
                assert_eq!(
                    finish_framework_test(invocation, 0, result, &timer),
                    exit_code,
                    "finish must forward the tool's exit code"
                );

                let conn = rusqlite::Connection::open(&db_path).expect("open history");
                conn.query_row(
                    "SELECT input_tokens, output_tokens FROM commands",
                    [],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                )
                .expect("read the tracked row")
            })
        })
    }

    #[test]
    fn test_vitest_invocation_runs_vitest() {
        let invocation = vitest_invocation(&args(&["src/a.test.ts"]));

        assert_eq!(invocation.framework, "vitest");
    }

    #[test]
    fn test_jest_invocation_runs_jest_once_with_json_output() {
        let invocation = jest_invocation(&args(&["src/a.test.js"]));

        assert_eq!(invocation.framework, "jest");
        assert_eq!(
            invocation.args,
            args(&["--no-watch", "--json", "src/a.test.js"])
        );
        assert!(!invocation.passthrough);
    }

    #[test]
    fn test_jest_invocation_drops_run_json_reporter_and_watch_args() {
        let invocation = jest_invocation(&args(&[
            "run",
            "--json",
            "--reporters=default",
            "--watch",
            "-t",
            "adds",
            "src/a.test.js",
        ]));

        assert_eq!(
            invocation.args,
            args(&["--no-watch", "--json", "-t", "adds", "src/a.test.js"])
        );
    }

    #[test]
    fn test_jest_invocation_keeps_run_after_first_arg() {
        let invocation = jest_invocation(&args(&["-t", "run", "src/ok.test.js"]));

        assert_eq!(
            invocation.args,
            args(&["--no-watch", "--json", "-t", "run", "src/ok.test.js"])
        );

        let invocation = jest_invocation(&args(&["run", "-t", "run"]));

        assert_eq!(
            invocation.args,
            args(&["--no-watch", "--json", "-t", "run"])
        );

        // Only the raw first argument is checked, before skipped flags are removed.
        let invocation = jest_invocation(&args(&["--watch", "run"]));

        assert_eq!(invocation.args, args(&["--no-watch", "--json", "run"]));

        // Only the first leading `run` is dropped, not every leading `run`.
        let invocation = jest_invocation(&args(&["run", "run"]));

        assert_eq!(invocation.args, args(&["--no-watch", "--json", "run"]));
    }

    #[test]
    fn test_vitest_parser_json() {
        let json = r#"{
            "numTotalTests": 13,
            "numPassedTests": 13,
            "numFailedTests": 0,
            "numPendingTests": 0,
            "testResults": [],
            "startTime": 1000
        }"#;

        let result = VitestParser::parse(json);
        assert_eq!(result.tier(), 1);
        assert!(result.is_ok());

        let data = result.unwrap();
        assert_eq!(data.total, 13);
        assert_eq!(data.passed, 13);
        assert_eq!(data.failed, 0);
        assert_eq!(data.duration_ms, None);
    }

    #[test]
    fn test_vitest_parser_regex_fallback() {
        let text = r#"
 Test Files  2 passed (2)
      Tests  13 passed (13)
   Duration  450ms
        "#;

        let result = VitestParser::parse(text);
        assert_eq!(result.tier(), 2); // Degraded
        assert!(result.is_ok());

        let data = result.unwrap();
        assert_eq!(data.passed, 13);
        assert_eq!(data.failed, 0);
    }

    #[test]
    fn test_vitest_parser_passthrough() {
        let invalid = "random output with no structure";
        let result = VitestParser::parse(invalid);
        assert_eq!(result.tier(), 3); // Passthrough
        assert!(!result.is_ok());
    }

    #[test]
    fn test_strip_ansi() {
        let input = "\x1b[32m✓\x1b[0m test passed";
        let output = strip_ansi(input);
        assert_eq!(output, "✓ test passed");
        assert!(!output.contains("\x1b"));
    }

    #[test]
    fn test_vitest_parser_with_pnpm_prefix() {
        let input = r#"
Scope: all 6 workspace projects
 WARN  deprecated inflight@1.0.6: This module is not supported

{"numTotalTests": 13, "numPassedTests": 13, "numFailedTests": 0, "numPendingTests": 0, "testResults": [], "startTime": 1000}
"#;
        let result = VitestParser::parse(input);
        assert_eq!(result.tier(), 1, "Should succeed with Tier 1 (full parse)");
        assert!(result.is_ok());

        let data = result.unwrap();
        assert_eq!(data.total, 13);
        assert_eq!(data.passed, 13);
        assert_eq!(data.failed, 0);
    }

    #[test]
    fn test_vitest_parser_with_dotenv_prefix() {
        let input = r#"[dotenv] Loading environment variables from .env
[dotenv] Injected 5 variables

{"numTotalTests": 5, "numPassedTests": 4, "numFailedTests": 1, "numPendingTests": 0, "testResults": [], "startTime": 2000}
"#;
        let result = VitestParser::parse(input);
        assert_eq!(result.tier(), 1, "Should succeed with Tier 1 (full parse)");
        assert!(result.is_ok());

        let data = result.unwrap();
        assert_eq!(data.total, 5);
        assert_eq!(data.passed, 4);
        assert_eq!(data.failed, 1);
        assert_eq!(data.duration_ms, None);
    }

    #[test]
    fn test_vitest_parser_with_nested_json() {
        let input = r#"prefix text
{"numTotalTests": 2, "numPassedTests": 2, "numFailedTests": 0, "numPendingTests": 0, "testResults": [{"name": "test.js", "assertionResults": [{"fullName": "nested test", "status": "passed", "failureMessages": []}]}], "startTime": 1000}
"#;
        let result = VitestParser::parse(input);
        assert_eq!(result.tier(), 1, "Should succeed with Tier 1 (full parse)");
        assert!(result.is_ok());

        let data = result.unwrap();
        assert_eq!(data.total, 2);
        assert_eq!(data.passed, 2);
    }

    #[test]
    fn test_vitest_effective_args_inject_json_and_default_reporters_by_default() {
        let effective = vitest_invocation(&args(&["run", "constants.test.ts", "--watch"]));

        assert!(!effective.passthrough);
        assert_eq!(
            effective.args,
            args(&[
                "run",
                "--reporter=json",
                "--reporter=default",
                "constants.test.ts"
            ])
        );
    }

    #[test]
    fn test_raw_output_joins_report_to_what_the_command_printed() {
        assert_eq!(raw_output("", "", Some("{}")), "{}");
        assert_eq!(raw_output("out\n", "warn\n", Some("{}")), "out\nwarn\n{}");
        assert_eq!(raw_output("out\n", "warn\n", None), "out\nwarn\n");
    }

    #[test]
    fn test_vitest_savings_baseline_is_default_reporter_output_without_the_report() {
        let dir = tempfile::tempdir().expect("temp dir");
        let report_path = dir.path().join("output.json");
        std::fs::write(&report_path, MINIMAL_REPORT).expect("write report");
        let default_output = " ✓ pass.test.mjs (1 test) 2ms\n\n Test Files  1 passed (1)\n      Tests  1 passed (1)\n";
        let stderr = "stderr warning\n";
        let stdout = format!(
            "{default_output}JSON report written to {}\n",
            report_path.display()
        );

        let (visible_stdout, report) = report_named_in(&stdout);
        assert_eq!(report.as_deref(), Some(MINIMAL_REPORT));

        let baseline = tracking_baseline(
            "vitest",
            false,
            visible_stdout.as_ref(),
            stderr,
            report.as_deref(),
        );
        assert_eq!(baseline, format!("{default_output}{stderr}"));
        assert!(!baseline.contains("numTotalTests"));
    }

    #[test]
    fn test_vitest_stdout_json_baseline_strips_report_and_keeps_default_text_and_stderr() {
        let before = "\n RUN  v4.1.12 /repo\n\n ✓ pass.test.mjs (1 test) 6ms\n";
        let after = "\n Test Files  1 passed (1)\n      Tests  1 passed (1)\n";
        let stdout = format!("{before}{MINIMAL_REPORT}{after}");
        let stderr = "stderr warning\n";

        let baseline = tracking_baseline("vitest", false, &stdout, stderr, None);

        assert_eq!(baseline, format!("{before}{after}{stderr}"));
        assert!(!baseline.contains("numTotalTests"));
    }

    #[test]
    fn test_vitest_json_report_only_stdout_keeps_the_fallback_baseline() {
        assert_eq!(
            tracking_baseline("vitest", false, MINIMAL_REPORT, "", None),
            MINIMAL_REPORT
        );
    }

    #[test]
    fn test_baseline_keeps_json_for_explicit_reporter_and_jest() {
        let stdout = format!("default output\n{MINIMAL_REPORT}\n");
        assert_eq!(tracking_baseline("vitest", true, &stdout, "", None), stdout);
        assert_eq!(
            tracking_baseline("jest", false, MINIMAL_REPORT, "", None),
            MINIMAL_REPORT
        );
    }

    #[test]
    fn test_vitest_stdout_json_run_tracks_baseline_not_raw_report() {
        let invocation = TestInvocation {
            framework: "vitest",
            args: Vec::new(),
            passthrough: false,
        };
        let before = "\n RUN  v4.1.12 /repo\n\n ✓ pass.test.mjs (1 test) 6ms\n";
        let after = "\n Test Files  1 passed (1)\n      Tests  1 passed (1)\n   Duration  443ms\n";
        let stdout = format!("{before}{MINIMAL_REPORT}{after}");
        let stderr = "stderr warning\n";
        let expected_baseline = format!("{before}{after}{stderr}");

        let (input, output) = finish_and_read_tracked(&invocation, &stdout, stderr, 0);

        assert_eq!(input, tracking::estimate_tokens(&expected_baseline) as i64);
        assert!(input < tracking::estimate_tokens(&format!("{stdout}{stderr}")) as i64);
        assert!(output > 0);
    }

    #[test]
    fn test_vitest_file_report_run_tracks_baseline_not_raw_report() {
        let reports = tempfile::tempdir().expect("report dir");
        let report_path = reports.path().join("output.json");
        std::fs::write(&report_path, MINIMAL_REPORT).expect("write report");
        let invocation = TestInvocation {
            framework: "vitest",
            args: Vec::new(),
            passthrough: false,
        };
        let default_output = "\n RUN  v5.1.2 /repo\n\n ✓ pass.test.mjs (1 test) 7ms\n\n Test Files  1 passed (1)\n      Tests  1 passed (1)\n";
        let stderr = "stderr warning\n";
        let stdout = format!(
            "{default_output}JSON report written to {}\n",
            report_path.display()
        );

        let (input, output) = finish_and_read_tracked(&invocation, &stdout, stderr, 0);

        let expected_baseline = format!("{default_output}{stderr}");
        let raw = raw_output(default_output, stderr, Some(MINIMAL_REPORT));
        assert_eq!(input, tracking::estimate_tokens(&expected_baseline) as i64);
        assert!(input < tracking::estimate_tokens(&raw) as i64);
        assert!(output > 0);
    }

    #[test]
    fn test_read_report_keeps_a_report_that_is_not_valid_utf8() {
        let file = tempfile::NamedTempFile::new().expect("temp file");
        std::fs::write(file.path(), b"{\"name\": \"\xff\"}").expect("write report");

        let report = read_report(file.path()).expect("report is read");

        assert!(report.starts_with("{\"name\": \""), "{}", report);

        std::fs::write(file.path(), b" \n").expect("write report");
        assert_eq!(read_report(file.path()), None);
    }

    const MINIMAL_REPORT: &str = r#"{"numTotalTests": 1, "numPassedTests": 1, "numFailedTests": 0, "numPendingTests": 0, "testResults": []}"#;

    #[test]
    fn test_report_named_in_stdout_is_read_and_its_notice_dropped() {
        let dir = tempfile::tempdir().expect("temp dir");
        let old = dir.path().join("old.json");
        let results = dir.path().join("results.json");
        std::fs::write(&old, "{}").expect("write old");
        std::fs::write(&results, MINIMAL_REPORT).expect("write report");
        let stdout = format!(
            "> proj test\nJSON report written to {}\nJSON report written to {}\r\n",
            old.display(),
            results.display()
        );

        let (rest, report) = report_named_in(&stdout);

        assert_eq!(report.as_deref(), Some(MINIMAL_REPORT));
        assert_eq!(
            rest,
            format!("> proj test\nJSON report written to {}\n", old.display())
        );
    }

    #[test]
    fn test_file_named_in_stdout_that_is_not_a_report_is_not_read() {
        let dir = tempfile::tempdir().expect("temp dir");
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, "token=abc").expect("write file");
        let missing = dir.path().join("missing.json");

        for path in [&secret, &missing] {
            let stdout = format!("JSON report written to {}\n", path.display());
            let (rest, report) = report_named_in(&stdout);
            assert_eq!(report, None);
            assert_eq!(rest, stdout);
        }
        let (rest, report) = report_named_in(MINIMAL_REPORT);
        assert_eq!(report, None);
        assert_eq!(rest, MINIMAL_REPORT);
    }

    #[test]
    fn test_coverage_report_keeps_vitest_table_and_threshold_errors_only() {
        let table = " % Coverage report from v8\n----------|---------|\nFile      | % Stmts |\n----------|---------|\nAll files |      40 |\n----------|---------|";
        let stdout = format!("{}\n{}\n", MINIMAL_REPORT, table);
        let stderr = "some warning\nERROR: Coverage for lines (66.66%) does not meet global threshold (100%)\n";

        assert_eq!(
            coverage_report(&stdout, stderr).as_deref(),
            Some(format!("{}\n\nERROR: Coverage for lines (66.66%) does not meet global threshold (100%)", table.trim()).as_str())
        );
        assert_eq!(
            coverage_report(&format!("{}\n{}", table, MINIMAL_REPORT), "").as_deref(),
            Some(table.trim())
        );
        assert_eq!(
            coverage_report(&format!("{}{}", MINIMAL_REPORT, table), "").as_deref(),
            Some(table.trim())
        );
        assert_eq!(coverage_report(MINIMAL_REPORT, "some warning\n"), None);
    }

    #[test]
    fn test_failure_messages_drop_frames_from_dependencies() {
        let message = "AssertionError: expected 1 to be 2\n    at /repo/tests/a.test.js:3:29\n    at file:///repo/node_modules/@vitest/runner/dist/index.js:302:11\n    at new Promise (<anonymous>)\n    at node:internal/process/task_queues:95:5\nat node_modules is mentioned in the message";

        assert_eq!(
            without_dependency_frames(message),
            "AssertionError: expected 1 to be 2\n    at /repo/tests/a.test.js:3:29\nat node_modules is mentioned in the message"
        );
    }

    #[test]
    fn test_failure_message_without_dependency_frames_is_kept_as_is() {
        let message = "TypeError: boom\n    at f (a.js:1:1)\n";

        assert_eq!(without_dependency_frames(message), message);
    }

    #[test]
    fn test_failure_thrown_inside_a_dependency_keeps_its_first_frame() {
        let message = "TypeError: boom\n    at parse (/repo/node_modules/lib/index.js:1:1)\n    at run (/repo/node_modules/lib/run.js:2:2)";

        assert_eq!(
            without_dependency_frames(message),
            "TypeError: boom\n    at parse (/repo/node_modules/lib/index.js:1:1)"
        );
    }

    #[test]
    fn test_jest_suite_that_fails_to_run_shows_its_error_without_dependency_frames() {
        let report = r#"{"numTotalTests": 0, "numPassedTests": 0, "numFailedTests": 0, "numPendingTests": 0, "testResults": [{"name": "/repo/tests/l1.test.js", "status": "failed", "message": "  ● Test suite failed to run\n\n    Cannot find module 'missing' from 'tests/l1.test.js'\n\n      at Resolver._throwModNotFoundError (node_modules/jest-resolve/build/index.js:1031:11)\n      at Object.require (tests/l1.test.js:1:15)", "assertionResults": []}]}"#;

        let filtered = format_test_output("jest", None, report, report, false, 0);

        assert!(
            filtered.text.contains("Cannot find module 'missing'"),
            "{}",
            filtered.text
        );
        assert!(
            filtered
                .text
                .contains("at Object.require (tests/l1.test.js:1:15)"),
            "{}",
            filtered.text
        );
        assert!(!filtered.text.contains("node_modules"), "{}", filtered.text);
    }

    #[test]
    fn test_vitest_reads_report_file_instead_of_stdout() {
        let stdout = "JSON report written to /project/.vitest/json/output.json\n";
        let report = r#"{"numTotalTests": 3, "numPassedTests": 2, "numFailedTests": 1, "numPendingTests": 0, "testResults": [{"name": "math.test.ts", "assertionResults": [{"fullName": "math adds", "status": "failed", "failureMessages": ["expected 3 to be 4"]}]}]}"#;

        let filtered = format_test_output("vitest", Some(report), stdout, stdout, false, 0);

        assert!(!filtered.text.contains("JSON report written"));
        assert!(filtered.text.contains("math adds"), "{}", filtered.text);
        assert!(
            filtered.text.contains("expected 3 to be 4"),
            "{}",
            filtered.text
        );
    }

    #[test]
    fn test_vitest_file_that_fails_to_load_shows_its_error() {
        let report = r#"{"numTotalTestSuites": 1, "numFailedTestSuites": 1, "numTotalTests": 0, "numPassedTests": 0, "numFailedTests": 0, "numPendingTests": 0, "success": false, "testResults": [{"assertionResults": [], "status": "failed", "message": "Cannot find module '../src/does-not-exist.js' imported from /repo/tests/a.test.js", "name": "/repo/tests/a.test.js"}]}"#;

        let filtered = format_test_output("vitest", Some(report), "", report, false, 0);

        assert_eq!(
            filtered.text,
            "PASS (0) FAIL (0)\n\n1. /repo/tests/a.test.js\n   Cannot find module '../src/does-not-exist.js' imported from /repo/tests/a.test.js"
        );
    }

    #[test]
    fn test_report_with_unexpected_file_fields_still_parses() {
        let report = r#"{"numTotalTests": 1, "numPassedTests": 1, "numFailedTests": 0, "numPendingTests": 0, "testResults": [{"name": "math.test.js", "status": 1, "message": null, "assertionResults": []}, {"name": "sum.test.js", "status": "failed", "message": {"text": "boom"}, "assertionResults": []}]}"#;

        let filtered = format_test_output("vitest", Some(report), "", report, false, 0);

        assert_eq!(filtered.text, "PASS (1) FAIL (0)");
    }

    #[test]
    fn test_file_message_is_not_repeated_when_its_tests_report_the_failure() {
        let report = r#"{"numTotalTests": 1, "numPassedTests": 0, "numFailedTests": 1, "numPendingTests": 0, "testResults": [{"name": "math.test.js", "status": "failed", "message": "math adds\n\nexpected 3 to be 4", "assertionResults": [{"fullName": "math adds", "status": "failed", "failureMessages": ["expected 3 to be 4"]}]}]}"#;

        let filtered = format_test_output("jest", None, report, report, false, 0);

        assert_eq!(
            filtered.text,
            "PASS (0) FAIL (1)\n\n1. math adds\n   expected 3 to be 4"
        );
    }

    #[test]
    fn test_vitest_effective_args_preserve_explicit_reporter_equals() {
        let effective = vitest_invocation(&args(&["constants.test.ts", "--reporter=verbose"]));

        assert!(effective.passthrough);
        assert_eq!(
            effective.args,
            args(&["run", "constants.test.ts", "--reporter=verbose"])
        );
    }

    #[test]
    fn test_vitest_effective_args_preserve_explicit_reporter_value() {
        let effective = vitest_invocation(&args(&[
            "run",
            "constants.test.ts",
            "--reporter",
            "verbose",
        ]));

        assert!(effective.passthrough);
        assert_eq!(
            effective.args,
            args(&["run", "constants.test.ts", "--reporter", "verbose"])
        );
    }

    #[test]
    fn test_vitest_reporter_after_dashdash_is_a_filter_not_a_reporter() {
        let effective = vitest_invocation(&args(&["tests", "--", "--reporter=verbose"]));

        assert!(!effective.passthrough);
        assert_eq!(
            effective.args,
            args(&[
                "run",
                "--reporter=json",
                "--reporter=default",
                "tests",
                "--",
                "--reporter=verbose"
            ])
        );
    }

    #[test]
    fn test_vitest_reporter_after_a_flag_is_still_a_reporter() {
        let effective = vitest_invocation(&args(&["-t", "--reporter=verbose"]));

        assert!(effective.passthrough);
        assert_eq!(effective.args, args(&["run", "-t", "--reporter=verbose"]));
    }

    #[test]
    fn test_vitest_explicit_reporter_keeps_verbose_output() {
        let output = r#"
 ✓ constants/publicPaths.test.ts > public paths > keeps docs path
 ✓ constants/publicPaths.test.ts > public paths > keeps app path

 Test Files  1 passed (1)
      Tests  2 passed (2)
   Duration  450ms
"#;

        let filtered = format_test_output("vitest", None, output, output, true, 0);

        assert!(filtered.text.contains("keeps docs path"));
        assert!(filtered.text.contains("keeps app path"));
        assert!(filtered.text.contains("Tests  2 passed"));
        assert!(!filtered.truncated);
    }

    #[test]
    fn test_vitest_explicit_reporter_truncated_output_adds_recovery_hint() {
        let output = format!(
            "{}\n Test Files  1 passed (1)\n      Tests  80 passed (80)\n",
            " ✓ constants/publicPaths.test.ts > public paths > keeps verbose case\n".repeat(80)
        );

        let filtered = format_passthrough_output_with_limit(&output, 200);
        let rendered = render_test_output_with_hints(
            &filtered,
            &output,
            "vitest_run",
            0,
            |raw, label| {
                assert_eq!(raw, output);
                assert_eq!(label, "vitest_run");
                Some("[full output: /tmp/vitest_run.log]".to_string())
            },
            |_, _, _| Some("[full output: wrong-path.log]".to_string()),
        );

        assert!(filtered.truncated);
        assert!(rendered.contains("[RTK:PASSTHROUGH] Output truncated"));
        assert!(rendered.contains("[full output: /tmp/vitest_run.log]"));
        assert!(!rendered.contains("wrong-path.log"));
    }

    // --- Tier 3 (Passthrough) content-loss + tracking regression tests ---

    #[test]
    fn test_genuine_parse_failure_with_stdout_marks_parse_failure_and_keeps_content() {
        let stdout = "random output with no structure that fails all parse tiers";
        let combined = stdout.to_string();

        let filtered = format_test_output("vitest", None, stdout, &combined, false, 0);

        assert!(filtered.is_parse_failure);
        assert!(filtered.text.contains("random output with no structure"));
    }

    #[test]
    fn test_genuine_parse_failure_empty_stdout_uses_combined_stderr() {
        // Regression: previously format_passthrough_output(stdout) was called
        // with an empty stdout, producing empty/near-empty output even though
        // stderr (part of `combined`) had real failure content.
        let stdout = "";
        let combined = "Error: could not resolve entry module 'src/index.ts'".to_string();

        let filtered = format_test_output("vitest", None, stdout, &combined, false, 0);

        assert!(filtered.is_parse_failure);
        assert!(
            filtered
                .text
                .contains("Error: could not resolve entry module")
        );
    }

    #[test]
    fn test_explicit_passthrough_requested_is_not_a_parse_failure() {
        let output = " ✓ some.test.ts > case\n Tests  1 passed (1)\n";

        let filtered = format_test_output("vitest", None, output, output, true, 0);

        assert!(!filtered.is_parse_failure);
        assert!(filtered.text.contains("Tests  1 passed"));
    }

    #[test]
    fn test_full_json_parse_is_not_a_parse_failure() {
        let json = r#"{
            "numTotalTests": 1,
            "numPassedTests": 1,
            "numFailedTests": 0,
            "numPendingTests": 0,
            "testResults": [],
            "startTime": 1000
        }"#;

        let filtered = format_test_output("vitest", None, json, json, false, 0);

        assert!(!filtered.is_parse_failure);
    }

    #[test]
    fn test_degraded_regex_fallback_is_not_a_parse_failure() {
        let text = r#"
 Test Files  1 passed (1)
      Tests  5 passed (5)
   Duration  10ms
        "#;

        let filtered = format_test_output("vitest", None, text, text, false, 0);

        assert!(!filtered.is_parse_failure);
    }

    /// The hint goes on the line after the report, reusing the report's own terminator,
    /// and stands alone when there is no report.
    #[test]
    fn test_vitest_hint_joins_without_a_blank_line() {
        let render = |text: &str| {
            render_test_output_with_hints(
                &FormattedTestOutput::new(text.to_string()),
                "raw",
                "vitest_run",
                1,
                |_, _| None,
                |_, _, _| Some("[full output: vitest_run.log]".to_string()),
            )
        };

        assert_eq!(
            render("Tests: 1 failed\n"),
            "Tests: 1 failed\n[full output: vitest_run.log]"
        );
        assert_eq!(render(""), "[full output: vitest_run.log]");
    }
}
