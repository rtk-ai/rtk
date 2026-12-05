//! Filters Vitest test output to show only failures.

use anyhow::{Context, Result};
use regex::Regex;
use serde::Deserialize;
use std::sync::LazyLock;

use crate::core::stream::exec_capture;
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
    #[serde(rename = "success", default)]
    success: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct VitestTestFile {
    name: String,
    #[serde(rename = "assertionResults")]
    assertion_results: Vec<VitestTest>,
    #[serde(default)]
    status: String,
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

                // numFailedTestSuites counts whole files with status=failed —
                // INCLUDING files that merely contain failing tests (vitest
                // sets status=failed for any file with a failing test, not
                // just load failures). Adding it to numFailedTests
                // double-counts every ordinary failing run, so only genuine
                // load failures (status=failed with zero assertionResults)
                // count on top. A genuine load failure reports status=failed
                // with assertionResults=0.
                let failed_suites = {
                    let load_failures = json
                        .test_results
                        .iter()
                        .filter(|f| f.status == "failed" && f.assertion_results.is_empty())
                        .count();
                    if load_failures > 0 {
                        load_failures
                    } else if json.success == Some(false) && failures.is_empty() {
                        1
                    } else {
                        0
                    }
                };

                let result = TestResult {
                    total: json.num_total_tests,
                    passed: json.num_passed_tests,
                    failed: json.num_failed_tests + failed_suites,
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

    // Failed suites first — but ONLY genuine load failures (status=failed with
    // zero assertionResults: syntax errors, import crashes). A file that merely
    // contains failing tests also reports status=failed, and counting those
    // here would double-count every ordinary failing run against
    // numFailedTests (see failed_suites computation in parse()).
    for file in &json.test_results {
        if file.status == "failed" && file.assertion_results.is_empty() {
            failures.push(TestFailure {
                test_name: format!("[suite] {}", file.name),
                file_path: file.name.clone(),
                error_message: format!("test file failed to load ({})", file.name),
                stack_trace: None,
            });
        }
    }

    for file in &json.test_results {
        for test in &file.assertion_results {
            if test.status == "failed" {
                let error_message = test.failure_messages.join("\n");
                failures.push(TestFailure {
                    test_name: test.full_name.clone(),
                    file_path: file.name.clone(),
                    error_message,
                    stack_trace: None,
                });
            }
        }
    }

    failures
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
        effective.push("--reporter=json".to_string());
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
    let combined = result.combined();

    let filtered = format_test_output(
        framework,
        &result.stdout,
        &combined,
        invocation.passthrough,
        verbose,
    );
    let tee_label = format!("{}_run", framework);

    let rendered = render_test_output(&filtered, &combined, &tee_label, result.exit_code);
    // Never render an all-green verdict when the test runner exited non-zero.
    let guarded = crate::core::guard::guard_exit(&combined, result.exit_code, framework, &rendered);
    // The guard swaps the whole rendered body (verdict + recovery hint) for
    // the failure fallback: re-attach the hint so a capped raw tail stays
    // recoverable. None when the guard kept the body (it already carries its
    // hint) or the output sits below the tee floor.
    let hint = (guarded != rendered)
        .then(|| crate::core::tee::tee_and_hint(&combined, &tee_label, result.exit_code))
        .flatten();
    let shown = crate::core::runner::emit_guarded(&guarded, hint.as_deref(), &combined);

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
            &combined,
            &shown,
        );
    }

    if !result.success() {
        return Ok(result.exit_code);
    }
    Ok(0)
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

fn has_explicit_vitest_reporter(args: &[String]) -> bool {
    args.iter()
        .any(|arg| arg == "--reporter" || arg.starts_with("--reporter="))
}

fn should_skip_vitest_arg(arg: &str) -> bool {
    arg == "run" || arg.starts_with("--json") || arg.starts_with("--watch")
}

fn format_test_output(
    framework: &str,
    stdout: &str,
    combined: &str,
    passthrough_requested: bool,
    verbose: u8,
) -> FormattedTestOutput {
    if passthrough_requested {
        return format_passthrough_output(combined);
    }

    let parse_result = VitestParser::parse(stdout);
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
    fn test_vitest_parser_failed_suite_counts_as_failure() {
        // A test file that fails to load (syntax error, empty
        // assertionResults) reports numFailedTestSuites > 0 even when
        // numFailedTests is 0. It must not render as an all-green run.
        let json = r#"{
            "numTotalTests": 10,
            "numPassedTests": 10,
            "numFailedTests": 0,
            "numFailedTestSuites": 1,
            "numPendingTests": 0,
            "success": false,
            "testResults": [
                {"name": "src/broken.spec.ts", "status": "failed", "assertionResults": []},
                {"name": "src/ok.spec.ts", "status": "passed", "assertionResults": [
                    {"fullName": "ok test", "status": "passed", "failureMessages": []}
                ]}
            ],
            "startTime": 1000
        }"#;

        let result = VitestParser::parse(json);
        let data = result.unwrap();
        assert_eq!(data.failed, 1, "failed suites must count as failures");
        assert!(
            data.failures
                .iter()
                .any(|f| f.test_name.contains("broken.spec.ts")),
            "failed suite must appear in failures list"
        );

        let rendered = data.format(FormatMode::Compact);
        assert!(rendered.contains("FAIL (1)"), "got: {}", rendered);
        assert!(rendered.contains("broken.spec.ts"), "got: {}", rendered);
    }

    #[test]
    fn test_vitest_parser_does_not_double_count_failing_files() {
        // Review round 1: vitest sets status=failed for any file that merely
        // contains a failing test. Adding numFailedTestSuites to
        // numFailedTests double-counts every ordinary failing run
        // (2 failing tests in 1 of 2 files rendered FAIL (3) against total 4).
        // Only genuine load failures (status=failed with zero
        // assertionResults) count on top of numFailedTests.
        let json = r#"{
            "numTotalTests": 4,
            "numPassedTests": 2,
            "numFailedTests": 2,
            "numFailedTestSuites": 1,
            "numPendingTests": 0,
            "success": false,
            "testResults": [
                {"name": "pass.spec.ts", "status": "passed", "assertionResults": [
                    {"fullName": "a", "status": "passed", "failureMessages": []},
                    {"fullName": "b", "status": "passed", "failureMessages": []}
                ]},
                {"name": "fail.spec.ts", "status": "failed", "assertionResults": [
                    {"fullName": "c", "status": "passed", "failureMessages": []},
                    {"fullName": "d", "status": "failed", "failureMessages": ["boom"]},
                    {"fullName": "e", "status": "failed", "failureMessages": ["boom"]}
                ]}
            ],
            "startTime": 1000
        }"#;

        let result = VitestParser::parse(json);
        let data = result.unwrap();
        assert_eq!(
            data.failed, 2,
            "failing files must not double-count, got: {}",
            data.failed
        );
        assert!(
            !data
                .failures
                .iter()
                .any(|f| f.test_name.contains("[suite]")),
            "ordinary failing tests must not gain a [suite] entry: {:?}",
            data.failures
                .iter()
                .map(|f| &f.test_name)
                .collect::<Vec<_>>()
        );
        assert!(
            data.failures
                .iter()
                .any(|f| f.error_message.contains("boom")),
            "real assertion messages must survive: {:?}",
            data.failures
                .iter()
                .map(|f| &f.error_message)
                .collect::<Vec<_>>()
        );
        let rendered = data.format(FormatMode::Compact);
        assert!(rendered.contains("FAIL (2)"), "got: {}", rendered);
    }

    #[test]
    fn test_vitest_parser_success_false_without_suites_counts_as_failure() {
        // success:false with no failed tests and no failed suites (e.g. a
        // crash outside the test results) must not render all-green.
        let json = r#"{
            "numTotalTests": 5,
            "numPassedTests": 5,
            "numFailedTests": 0,
            "numPendingTests": 0,
            "success": false,
            "testResults": [],
            "startTime": 1000
        }"#;

        let result = VitestParser::parse(json);
        let data = result.unwrap();
        assert_eq!(data.failed, 1, "success:false must count as a failure");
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
    fn test_vitest_effective_args_inject_json_reporter_by_default() {
        let effective = vitest_invocation(&args(&["run", "constants.test.ts", "--watch"]));

        assert!(!effective.passthrough);
        assert_eq!(
            effective.args,
            args(&["run", "--reporter=json", "constants.test.ts"])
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
    fn test_vitest_explicit_reporter_keeps_verbose_output() {
        let output = r#"
 ✓ constants/publicPaths.test.ts > public paths > keeps docs path
 ✓ constants/publicPaths.test.ts > public paths > keeps app path

 Test Files  1 passed (1)
      Tests  2 passed (2)
   Duration  450ms
"#;

        let filtered = format_test_output("vitest", output, output, true, 0);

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

        let filtered = format_test_output("vitest", stdout, &combined, false, 0);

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

        let filtered = format_test_output("vitest", stdout, &combined, false, 0);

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

        let filtered = format_test_output("vitest", output, output, true, 0);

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

        let filtered = format_test_output("vitest", json, json, false, 0);

        assert!(!filtered.is_parse_failure);
    }

    #[test]
    fn test_degraded_regex_fallback_is_not_a_parse_failure() {
        let text = r#"
 Test Files  1 passed (1)
      Tests  5 passed (5)
   Duration  10ms
        "#;

        let filtered = format_test_output("vitest", text, text, false, 0);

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
