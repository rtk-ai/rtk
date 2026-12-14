//! Filters Vitest test output to show only failures.

use anyhow::{Context, Result};
use regex::Regex;
use serde::Deserialize;
use std::borrow::Cow;
use std::path::Path;
use std::sync::LazyLock;

use crate::core::arg_tokenizer;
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
                let error_message = test.failure_messages.join("\n");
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
                error_message: message.to_string(),
                stack_trace: None,
            });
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
    let report_file = if asks_vitest_for_usage(args) {
        None
    } else {
        tempfile::Builder::new()
            .prefix("rtk_vitest_")
            .suffix(".json")
            .tempfile()
            .map(tempfile::NamedTempFile::into_temp_path)
            .ok()
    };
    run_framework_test(
        vitest_invocation(args, report_file.as_deref()),
        report_file.as_deref(),
        verbose,
    )
}

fn asks_vitest_for_usage(args: &[String]) -> bool {
    let mut cmd = package_manager_exec("vitest");
    cmd.args(vitest_invocation(args, None).args);
    crate::core::runner::requests_help(&cmd)
}

pub fn run_jest(args: &[String], verbose: u8) -> Result<i32> {
    run_framework_test(jest_invocation(args), None, verbose)
}

/// What `rtk vitest` or `rtk jest` spawns: the tool, the arguments it gets,
/// and whether the user's own reporter output is shown instead of parsed.
struct TestInvocation {
    framework: &'static str,
    args: Vec<String>,
    passthrough: bool,
}

fn vitest_invocation(args: &[String], report_path: Option<&Path>) -> TestInvocation {
    let passthrough = has_explicit_vitest_reporter(args);
    let mut effective = vec!["run".to_string()];

    if !passthrough {
        effective.push("--reporter=json".to_string());
        if let Some(path) = report_path.filter(|_| !has_explicit_vitest_output_file(args)) {
            effective.push(format!("--outputFile.json={}", path.display()));
        }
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

fn run_framework_test(
    invocation: TestInvocation,
    report_path: Option<&Path>,
    verbose: u8,
) -> Result<i32> {
    let timer = tracking::TimedExecution::start();
    let framework = invocation.framework;
    let mut cmd = package_manager_exec(framework);
    cmd.args(&invocation.args);

    let result = exec_capture(&mut cmd).context(format!("Failed to run {}", framework))?;
    let report = report_path.and_then(read_report);
    let stdout = without_report_notice(&result.stdout, report_path);
    let raw = raw_output(&stdout, &result.stderr, report.as_deref());

    let mut filtered = format_test_output(
        framework,
        report.as_deref(),
        &stdout,
        &raw,
        invocation.passthrough,
        verbose,
    );
    if !invocation.passthrough && !result.success() {
        filtered.text.push_str(&format!(
            "\n{} exited with code {}",
            framework, result.exit_code
        ));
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
            &raw,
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

fn read_report(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let report = String::from_utf8_lossy(&bytes);
    (!report.trim().is_empty()).then(|| report.into_owned())
}

fn without_report_notice<'a>(stdout: &'a str, report_path: Option<&Path>) -> Cow<'a, str> {
    let Some(name) = report_path
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
    else {
        return Cow::Borrowed(stdout);
    };
    if !stdout.contains(name) {
        return Cow::Borrowed(stdout);
    }
    Cow::Owned(
        stdout
            .split_inclusive('\n')
            .filter(|line| {
                let line = line.trim_end();
                !(line.starts_with("JSON report written to ") && line.ends_with(name))
            })
            .collect(),
    )
}

fn raw_output(stdout: &str, stderr: &str, report: Option<&str>) -> String {
    let combined = format!("{}{}", stdout, stderr);
    match report {
        Some(report) if combined.trim().is_empty() => report.to_string(),
        Some(report) => format!("{}\n{}", combined.trim_end(), report),
        None => combined,
    }
}

fn has_explicit_vitest_reporter(args: &[String]) -> bool {
    args.iter()
        .any(|arg| arg == "--reporter" || arg.starts_with("--reporter="))
}

fn has_explicit_vitest_output_file(args: &[String]) -> bool {
    let tokens = arg_tokenizer::tokenize(args);
    arg_tokenizer::before_dashdash(&tokens).iter().any(|token| {
        token.kind == arg_tokenizer::TokenKind::Long
            && (token.text == "outputFile" || token.text == "outputFile.json")
    })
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

    #[test]
    fn test_vitest_invocation_runs_vitest() {
        let invocation = vitest_invocation(&args(&["src/a.test.ts"]), None);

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
    fn test_vitest_effective_args_inject_json_reporter_by_default() {
        let effective = vitest_invocation(&args(&["run", "constants.test.ts", "--watch"]), None);

        assert!(!effective.passthrough);
        assert_eq!(
            effective.args,
            args(&["run", "--reporter=json", "constants.test.ts"])
        );
    }

    #[test]
    fn test_vitest_effective_args_send_json_report_to_file() {
        let report = Path::new("/tmp/rtk_vitest_report.json");
        let effective = vitest_invocation(&args(&["run", "a.test.ts"]), Some(report));

        assert!(!effective.passthrough);
        assert_eq!(
            effective.args,
            args(&[
                "run",
                "--reporter=json",
                &format!("--outputFile.json={}", report.display()),
                "a.test.ts",
            ])
        );
    }

    #[test]
    fn test_vitest_effective_args_keep_explicit_output_file() {
        let report = Path::new("/tmp/rtk_vitest_report.json");
        for user_args in [
            args(&["a.test.ts", "--outputFile.json=out.json"]),
            args(&["a.test.ts", "--outputFile", "out.json"]),
            args(&["a.test.ts", "--outputFile=out.json"]),
        ] {
            let effective = vitest_invocation(&user_args, Some(report));
            assert!(
                !effective
                    .args
                    .iter()
                    .any(|arg| arg.contains("rtk_vitest_report")),
                "{:?}",
                effective.args
            );
        }
    }

    #[test]
    fn test_vitest_effective_args_other_reporter_output_file_keeps_json_report_file() {
        let report = Path::new("/tmp/rtk_vitest_report.json");
        let effective = vitest_invocation(
            &args(&["a.test.ts", "--outputFile.junit=junit.xml"]),
            Some(report),
        );

        assert_eq!(
            effective.args,
            args(&[
                "run",
                "--reporter=json",
                &format!("--outputFile.json={}", report.display()),
                "a.test.ts",
                "--outputFile.junit=junit.xml",
            ])
        );
    }

    #[test]
    fn test_usage_request_gets_no_report_file() {
        for form in [&["--help"][..], &["--version"], &["-h"], &["run", "--help"]] {
            assert!(asks_vitest_for_usage(&args(form)), "{form:?}");
        }
        for form in [&[][..], &["run"], &["-t", "help"], &["tests/help.test.ts"]] {
            assert!(!asks_vitest_for_usage(&args(form)), "{form:?}");
        }
    }

    #[test]
    fn test_without_report_notice_drops_only_the_line_naming_rtks_report() {
        let report = Path::new("/tmp/rtk_vitest_ab12.json");
        let stdout = "> proj test\nJSON report written to /private/tmp/rtk_vitest_ab12.json\nJSON report written to /proj/results.json\n";

        assert_eq!(
            without_report_notice(stdout, Some(report)),
            "> proj test\nJSON report written to /proj/results.json\n"
        );
        assert_eq!(
            without_report_notice(
                "JSON report written to C:/Users/a b/Temp/rtk_vitest_ab12.json\r\n",
                Some(report)
            ),
            ""
        );
        assert_eq!(without_report_notice(stdout, None), stdout);
    }

    #[test]
    fn test_raw_output_joins_report_to_what_the_command_printed() {
        assert_eq!(raw_output("", "", Some("{}")), "{}");
        assert_eq!(raw_output("out\n", "warn\n", Some("{}")), "out\nwarn\n{}");
        assert_eq!(raw_output("out\n", "warn\n", None), "out\nwarn\n");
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

    #[test]
    fn test_vitest_unparseable_report_is_shown_not_dropped() {
        let report = r#"{"numTotalTests": "3", "testResults": {}}"#;
        let raw = raw_output("", "", Some(report));

        let filtered = format_test_output("vitest", Some(report), "", &raw, false, 0);

        assert!(filtered.is_parse_failure);
        assert!(filtered.text.contains(report), "{}", filtered.text);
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
        let effective =
            vitest_invocation(&args(&["constants.test.ts", "--reporter=verbose"]), None);

        assert!(effective.passthrough);
        assert_eq!(
            effective.args,
            args(&["run", "constants.test.ts", "--reporter=verbose"])
        );
    }

    #[test]
    fn test_vitest_effective_args_preserve_explicit_reporter_value() {
        let effective = vitest_invocation(
            &args(&["run", "constants.test.ts", "--reporter", "verbose"]),
            None,
        );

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
