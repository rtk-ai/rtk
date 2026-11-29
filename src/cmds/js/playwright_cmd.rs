//! Filters Playwright E2E test output to show only failures.

use crate::core::arg_tokenizer::{self, Dialect, Flag, Grammar, ValueSpec};
use crate::core::shell::{display_args, with_args};
use crate::core::stream::exec_capture;
use crate::core::tracking;
use crate::core::utils::{detect_package_manager, resolved_command, strip_ansi};
use anyhow::{Context, Result};
use regex::Regex;
use serde::Deserialize;
use std::sync::LazyLock;

use crate::parser::{
    FormatMode, OutputParser, ParseResult, TestFailure, TestResult, TokenFormatter,
    emit_degradation_warning, emit_passthrough_warning, truncate_output, truncate_passthrough,
};

/// Matches real Playwright JSON reporter output (suites → specs → tests → results)
#[derive(Debug, Deserialize)]
struct PlaywrightJsonOutput {
    stats: PlaywrightStats,
    #[serde(default)]
    suites: Vec<PlaywrightSuite>,
    #[serde(default)]
    errors: Vec<PlaywrightError>,
}

#[derive(Debug, Deserialize)]
struct PlaywrightStats {
    expected: usize,
    unexpected: usize,
    skipped: usize,
    /// Duration in milliseconds (float in real Playwright output)
    #[serde(default)]
    duration: f64,
}

/// File-level or describe-level suite
#[derive(Debug, Deserialize)]
struct PlaywrightSuite {
    #[serde(default)]
    title: String,
    #[serde(default)]
    file: Option<String>,
    /// Individual test specs (test functions)
    #[serde(default)]
    specs: Vec<PlaywrightSpec>,
    /// Nested describe blocks
    #[serde(default)]
    suites: Vec<PlaywrightSuite>,
}

/// A single test function (may run in multiple browsers/projects)
#[derive(Debug, Deserialize)]
struct PlaywrightSpec {
    title: String,
    /// Overall pass/fail status across all projects
    ok: bool,
    /// Per-project/browser executions
    #[serde(default)]
    tests: Vec<PlaywrightExecution>,
}

/// A test execution in a specific browser/project
#[derive(Debug, Deserialize)]
struct PlaywrightExecution {
    /// "expected", "unexpected", "skipped", "flaky"
    status: String,
    #[serde(default)]
    results: Vec<PlaywrightAttempt>,
}

/// A single attempt/result for a test execution
#[derive(Debug, Deserialize)]
struct PlaywrightAttempt {
    /// "passed", "failed", "timedOut", "interrupted"
    status: String,
    /// Error details (array in Playwright >= v1.30)
    #[serde(default)]
    errors: Vec<PlaywrightError>,
    /// Singular error detail present on some Playwright versions
    #[serde(default)]
    error: Option<PlaywrightError>,
}

#[derive(Debug, Deserialize)]
struct PlaywrightError {
    #[serde(default)]
    message: String,
}

/// Parser for Playwright JSON output
pub struct PlaywrightParser;

impl OutputParser for PlaywrightParser {
    type Output = TestResult;

    fn parse(input: &str) -> ParseResult<TestResult> {
        // Tier 1: Try JSON parsing (with extraction fallback for noisy stdout)
        let json_result = serde_json::from_str::<PlaywrightJsonOutput>(input)
            .or_else(|err| extract_playwright_json(input).ok_or(err));

        match json_result {
            Ok(json) => {
                let mut failures = Vec::new();
                let mut total = 0;
                collect_test_results(&json.suites, &mut total, &mut failures);

                for err in &json.errors {
                    let msg = if err.message.trim().is_empty() {
                        "Playwright error".to_string()
                    } else {
                        err.message.clone()
                    };
                    failures.push(TestFailure {
                        test_name: "Playwright error".to_string(),
                        file_path: String::new(),
                        error_message: msg,
                        stack_trace: None,
                    });
                }

                let failed = if json.stats.unexpected == 0 && !json.errors.is_empty() {
                    json.errors.len()
                } else {
                    json.stats.unexpected
                };
                total = total.max(json.stats.expected + failed + json.stats.skipped);

                let result = TestResult {
                    total,
                    passed: json.stats.expected,
                    failed,
                    skipped: json.stats.skipped,
                    duration_ms: Some(json.stats.duration as u64),
                    failures,
                };

                ParseResult::Full(result)
            }
            Err(e) => {
                // Tier 2: Try regex extraction
                match extract_playwright_regex(input) {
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

fn extract_balanced_json_object(input: &str) -> Option<&str> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escape_next = false;

    for (byte_offset, ch) in input.char_indices() {
        if escape_next {
            escape_next = false;
            continue;
        }
        match ch {
            '\\' if in_string => escape_next = true,
            '"' => in_string = !in_string,
            '{' if !in_string => depth += 1,
            '}' if !in_string => {
                depth -= 1;
                if depth == 0 {
                    return Some(&input[..byte_offset + ch.len_utf8()]);
                }
            }
            _ => {}
        }
    }
    None
}

fn try_parse_json_candidates(
    input: &str,
    starts: impl Iterator<Item = usize>,
    unclosed_budget: &mut usize,
) -> Option<PlaywrightJsonOutput> {
    let mut skip_until = 0usize;
    for start in starts {
        if start < skip_until {
            continue;
        }
        if let Some(candidate) = extract_balanced_json_object(&input[start..]) {
            skip_until = start + candidate.len();
            if candidate.contains("\"stats\"")
                && let Ok(parsed) = serde_json::from_str::<PlaywrightJsonOutput>(candidate)
            {
                return Some(parsed);
            }
        } else {
            if *unclosed_budget == 0 {
                break;
            }
            *unclosed_budget -= 1;
        }
    }
    None
}

fn extract_playwright_json(input: &str) -> Option<PlaywrightJsonOutput> {
    if !input.contains("\"stats\"") {
        return None;
    }

    let mut unclosed_budget = 8usize;

    // 1. Scan line-start `{` positions first so non-JSON prefixes, prior JSON
    //    log lines, and trailing teardown logs around the report are skipped.
    let mut line_start = 0usize;
    let line_starts = input.split_inclusive('\n').filter_map(|line| {
        let cur = line_start;
        line_start += line.len();
        let trimmed = line.trim_start();
        trimmed
            .starts_with('{')
            .then_some(cur + line.len() - trimmed.len())
    });
    if let Some(parsed) = try_parse_json_candidates(input, line_starts, &mut unclosed_budget) {
        return Some(parsed);
    }

    // 2. Fallback for inline prefixes before `{` (e.g. ANSI sequences or `ready {...}`):
    //    try any `{` followed by a JSON object key without re-entering closed objects.
    let inline_starts = input.match_indices('{').filter_map(|(pos, _)| {
        input[pos + 1..]
            .trim_start()
            .starts_with('"')
            .then_some(pos)
    });
    try_parse_json_candidates(input, inline_starts, &mut unclosed_budget)
}

fn collect_test_results(
    suites: &[PlaywrightSuite],
    total: &mut usize,
    failures: &mut Vec<TestFailure>,
) {
    for suite in suites {
        let file_path = suite.file.as_deref().unwrap_or(&suite.title);

        for spec in &suite.specs {
            *total += 1;

            if !spec.ok {
                // Find the first failed execution and its error message
                let error_msg = spec
                    .tests
                    .iter()
                    .find(|t| t.status == "unexpected")
                    .and_then(|t| {
                        t.results
                            .iter()
                            .find(|r| r.status == "failed" || r.status == "timedOut")
                    })
                    .and_then(|r| r.errors.first().or(r.error.as_ref()))
                    .map(|e| e.message.clone())
                    .unwrap_or_else(|| "Test failed".to_string());

                failures.push(TestFailure {
                    test_name: spec.title.clone(),
                    file_path: file_path.to_string(),
                    error_message: error_msg,
                    stack_trace: None,
                });
            }
        }

        // Recurse into nested suites (describe blocks)
        collect_test_results(&suite.suites, total, failures);
    }
}

/// Tier 2: Extract test statistics using regex (degraded mode)
fn extract_playwright_regex(output: &str) -> Option<TestResult> {
    static SUMMARY_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(\d+)\s+(passed|failed|flaky|skipped)").unwrap());
    static DURATION_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\((\d+(?:\.\d+)?)(ms|s|m)\)").unwrap());

    let clean_output = strip_ansi(output);

    let mut passed = 0;
    let mut failed = 0;
    let mut skipped = 0;

    // Parse summary counts
    for caps in SUMMARY_RE.captures_iter(&clean_output) {
        let count: usize = caps[1].parse().unwrap_or(0);
        match &caps[2] {
            "passed" => passed = count,
            "failed" => failed = count,
            "skipped" => skipped = count,
            _ => {}
        }
    }

    // Parse duration
    let duration_ms = DURATION_RE.captures(&clean_output).and_then(|caps| {
        let value: f64 = caps[1].parse().ok()?;
        let unit = &caps[2];
        Some(match unit {
            "ms" => value as u64,
            "s" => (value * 1000.0) as u64,
            "m" => (value * 60000.0) as u64,
            _ => value as u64,
        })
    });

    // Only return if we found valid data
    let total = passed + failed + skipped;
    if total > 0 {
        Some(TestResult {
            total,
            passed,
            failed,
            skipped,
            duration_ms,
            failures: extract_failures_regex(&clean_output),
        })
    } else {
        None
    }
}

/// Extract failures using regex
fn extract_failures_regex(output: &str) -> Vec<TestFailure> {
    static TEST_PATTERN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[×✗]\s+.*?›\s+([^›]+\.spec\.[tj]sx?)").unwrap());

    let mut failures = Vec::new();

    for caps in TEST_PATTERN.captures_iter(output) {
        if let Some(spec) = caps.get(1) {
            failures.push(TestFailure {
                test_name: caps[0].to_string(),
                file_path: spec.as_str().to_string(),
                error_message: String::new(),
                stack_trace: None,
            });
        }
    }

    failures
}

/// Value-taking flags of `playwright test` (Commander.js / POSIX dialect) so
/// `--reporter` passed as another option's value (e.g. `--grep --reporter`)
/// is not mistaken for an explicit `--reporter` flag.
const PLAYWRIGHT_TEST_VALUE_FLAGS: &[Flag] = &[
    Flag::pair("c", "config").takes(ValueSpec::value()),
    Flag::pair("g", "grep").takes(ValueSpec::value()),
    Flag::long("grep-invert").takes(ValueSpec::value()),
    Flag::long("max-failures").takes(ValueSpec::value()),
    Flag::long("output").takes(ValueSpec::value()),
    Flag::long("project").takes(ValueSpec::value()),
    Flag::long("repeat-each").takes(ValueSpec::value()),
    Flag::long("reporter").takes(ValueSpec::value()),
    Flag::long("retries").takes(ValueSpec::value()),
    Flag::long("shard").takes(ValueSpec::value()),
    Flag::long("timeout").takes(ValueSpec::value()),
    Flag::long("global-timeout").takes(ValueSpec::value()),
    Flag::long("trace").takes(ValueSpec::value()),
    Flag::long("tsconfig").takes(ValueSpec::value()),
    Flag::long("ui-host").takes(ValueSpec::value()),
    Flag::long("ui-port").takes(ValueSpec::value()),
    Flag::long("update-source-method").takes(ValueSpec::value()),
    Flag::pair("j", "workers").takes(ValueSpec::value()),
];
const PLAYWRIGHT_TEST_GRAMMAR: Grammar =
    Grammar::new(Dialect::Posix, &[PLAYWRIGHT_TEST_VALUE_FLAGS]);

struct PlaywrightInvocation {
    args: Vec<String>,
    passthrough: bool,
}

fn playwright_invocation(args: &[String]) -> PlaywrightInvocation {
    let Some((first, rest)) = args.split_first() else {
        return PlaywrightInvocation {
            args: Vec::new(),
            passthrough: true,
        };
    };
    if first != "test" {
        return PlaywrightInvocation {
            args: args.to_vec(),
            passthrough: true,
        };
    }

    let tokens = arg_tokenizer::tokenize_grammar(rest, &PLAYWRIGHT_TEST_GRAMMAR);
    let before = arg_tokenizer::before_dashdash(&tokens);
    if arg_tokenizer::has_double_dash_flag(before, &PLAYWRIGHT_TEST_GRAMMAR, "reporter") {
        return PlaywrightInvocation {
            args: args.to_vec(),
            passthrough: true,
        };
    }

    let inject_at = arg_tokenizer::injection_point(&tokens, rest.len());
    let mut effective = Vec::with_capacity(args.len() + 1);
    effective.push(first.clone());
    effective.extend_from_slice(&rest[..inject_at]);
    effective.push("--reporter=json".to_string());
    effective.extend_from_slice(&rest[inject_at..]);

    PlaywrightInvocation {
        args: effective,
        passthrough: false,
    }
}

struct FormattedPlaywrightOutput {
    text: String,
    truncated: bool,
    is_parse_failure: bool,
}

fn format_explicit_passthrough(raw: &str, max_chars: usize) -> FormattedPlaywrightOutput {
    let truncated = raw.chars().count() > max_chars;
    FormattedPlaywrightOutput {
        text: truncate_output(raw, max_chars),
        truncated,
        is_parse_failure: false,
    }
}

fn format_playwright_output(
    stdout: &str,
    raw: &str,
    passthrough_requested: bool,
    verbose: u8,
) -> FormattedPlaywrightOutput {
    if passthrough_requested {
        let max_chars = crate::core::config::limits().passthrough_max_chars;
        return format_explicit_passthrough(raw, max_chars);
    }

    let parse_result = PlaywrightParser::parse(stdout);
    let mode = FormatMode::from_verbosity(verbose);

    match parse_result {
        ParseResult::Full(data) => {
            if verbose > 0 {
                eprintln!("playwright test (Tier 1: Full JSON parse)");
            }
            FormattedPlaywrightOutput {
                text: data.format(mode),
                truncated: false,
                is_parse_failure: false,
            }
        }
        ParseResult::Degraded(data, warnings) => {
            if verbose > 0 {
                emit_degradation_warning("playwright", &warnings.join(", "));
            }
            FormattedPlaywrightOutput {
                text: data.format(mode),
                truncated: false,
                is_parse_failure: false,
            }
        }
        ParseResult::Passthrough(_) => {
            emit_passthrough_warning("playwright", "All parsing tiers failed");
            // Truncate the combined stdout+stderr (`raw`), not the parser's
            // stdout-only truncated output — otherwise a stderr-only failure
            // (empty stdout) shows nothing, and the guard has no way to
            // recover content that was never in `filtered` to begin with.
            let mut out = format_explicit_passthrough(
                raw,
                crate::core::config::limits().passthrough_max_chars,
            );
            out.is_parse_failure = true;
            out
        }
    }
}

fn render_playwright_output_with_hints<F, T>(
    formatted: &FormattedPlaywrightOutput,
    raw: &str,
    passthrough_requested: bool,
    exit_code: i32,
    force_hint: F,
    tee_hint: T,
) -> String
where
    F: FnOnce(&str, &str) -> Option<String>,
    T: FnOnce(&str, &str, i32) -> Option<String>,
{
    let hint = if formatted.truncated {
        force_hint(raw, "playwright")
    } else if passthrough_requested {
        None
    } else {
        tee_hint(raw, "playwright", exit_code)
    };

    crate::core::runner::emit_guarded(&formatted.text, hint.as_deref(), raw)
}

pub fn run(args: &[String], verbose: u8) -> Result<i32> {
    let timer = tracking::TimedExecution::start();

    // Skip `which playwright` — it can find pyenv shims or other non-Node
    // binaries. Always resolve through the package manager.
    let pm = detect_package_manager();
    let mut cmd = match pm {
        "pnpm" => {
            let mut c = resolved_command("pnpm");
            c.arg("exec").arg("--").arg("playwright");
            c
        }
        "yarn" => {
            let mut c = resolved_command("yarn");
            c.arg("exec").arg("--").arg("playwright");
            c
        }
        _ => {
            let mut c = resolved_command("npx");
            c.arg("--no-install").arg("--").arg("playwright");
            c
        }
    };

    let invocation = playwright_invocation(args);
    cmd.args(&invocation.args);

    if verbose > 0 {
        eprintln!("Running: playwright {}", invocation.args.join(" "));
    }

    let result = exec_capture(&mut cmd)
        .context("Failed to run playwright (try: npm install -g playwright)")?;

    let raw =
        if !result.stdout.is_empty() && !result.stderr.is_empty() && !result.stdout.ends_with('\n')
        {
            format!("{}\n{}", result.stdout, result.stderr)
        } else {
            result.combined()
        };

    let formatted = format_playwright_output(&result.stdout, &raw, invocation.passthrough, verbose);
    let shown = render_playwright_output_with_hints(
        &formatted,
        &raw,
        invocation.passthrough,
        result.exit_code,
        crate::core::tee::force_tee_hint,
        crate::core::tee::tee_and_hint,
    );

    let tracked = with_args("playwright", &display_args(args));
    if formatted.is_parse_failure {
        // Tier 3 is a genuine parse failure, not token savings — record it
        // as such instead of feeding it into the savings timer.
        tracking::record_parse_failure_silent(
            &tracked,
            "All parsing tiers failed",
            !shown.trim().is_empty(),
        );
        timer.track_passthrough(&tracked, &tracking::passthrough_label(&tracked));
    } else if invocation.passthrough {
        timer.track_passthrough(&tracked, &tracking::passthrough_label(&tracked));
    } else {
        timer.track(&tracked, &format!("rtk {tracked}"), &raw, &shown);
    }

    // Preserve exit code for CI/CD
    if !result.success() {
        return Ok(result.exit_code);
    }

    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_playwright_parser_json() {
        // Real Playwright JSON structure: suites → specs, with float duration
        let json = r#"{
            "config": {},
            "stats": {
                "startTime": "2026-01-01T00:00:00.000Z",
                "expected": 1,
                "unexpected": 0,
                "skipped": 0,
                "flaky": 0,
                "duration": 7300.5
            },
            "suites": [
                {
                    "title": "auth",
                    "specs": [],
                    "suites": [
                        {
                            "title": "login.spec.ts",
                            "specs": [
                                {
                                    "title": "should login",
                                    "ok": true,
                                    "tests": [
                                        {
                                            "status": "expected",
                                            "results": [{"status": "passed", "errors": [], "duration": 2300}]
                                        }
                                    ]
                                }
                            ],
                            "suites": []
                        }
                    ]
                }
            ],
            "errors": []
        }"#;

        let result = PlaywrightParser::parse(json);
        assert_eq!(result.tier(), 1);
        assert!(result.is_ok());

        let data = result.unwrap();
        assert_eq!(data.passed, 1);
        assert_eq!(data.failed, 0);
        assert_eq!(data.duration_ms, Some(7300));
    }

    #[test]
    fn test_playwright_parser_json_float_duration() {
        // Real Playwright output uses float duration (e.g. 3519.7039999999997)
        let json = r#"{
            "stats": {
                "startTime": "2026-02-18T10:17:53.187Z",
                "expected": 4,
                "unexpected": 0,
                "skipped": 0,
                "flaky": 0,
                "duration": 3519.7039999999997
            },
            "suites": [],
            "errors": []
        }"#;

        let result = PlaywrightParser::parse(json);
        assert_eq!(result.tier(), 1);
        assert!(result.is_ok());

        let data = result.unwrap();
        assert_eq!(data.passed, 4);
        assert_eq!(data.duration_ms, Some(3519));
    }

    #[test]
    fn test_playwright_parser_json_with_failure() {
        let json = r#"{
            "stats": {
                "expected": 0,
                "unexpected": 1,
                "skipped": 0,
                "duration": 1500.0
            },
            "suites": [
                {
                    "title": "my.spec.ts",
                    "specs": [
                        {
                            "title": "should work",
                            "ok": false,
                            "tests": [
                                {
                                    "status": "unexpected",
                                    "results": [
                                        {
                                            "status": "failed",
                                            "errors": [{"message": "Expected true to be false"}],
                                            "duration": 500
                                        }
                                    ]
                                }
                            ]
                        }
                    ],
                    "suites": []
                }
            ],
            "errors": []
        }"#;

        let result = PlaywrightParser::parse(json);
        assert_eq!(result.tier(), 1);
        assert!(result.is_ok());

        let data = result.unwrap();
        assert_eq!(data.failed, 1);
        assert_eq!(data.failures.len(), 1);
        assert_eq!(data.failures[0].test_name, "should work");
        assert_eq!(data.failures[0].error_message, "Expected true to be false");
    }

    #[test]
    fn test_playwright_parser_regex_fallback() {
        let text = "3 passed (7.3s)";
        let result = PlaywrightParser::parse(text);
        assert_eq!(result.tier(), 2); // Degraded
        assert!(result.is_ok());

        let data = result.unwrap();
        assert_eq!(data.passed, 3);
        assert_eq!(data.failed, 0);
    }

    #[test]
    fn test_playwright_parser_passthrough() {
        let invalid = "random output";
        let result = PlaywrightParser::parse(invalid);
        assert_eq!(result.tier(), 3); // Passthrough
        assert!(!result.is_ok());
    }

    // --- Tier 3 (Passthrough) content-loss regression tests ---
    //
    // `run()` shells out to a real `playwright` binary and writes to a real
    // SQLite tracking DB, so it isn't practically unit-testable here. Instead
    // these tests exercise `truncate_passthrough` directly against the
    // function that mirrors exactly what the `ParseResult::Passthrough` arm
    // in `run()` does — plus the (already-pure) `emit_guarded` call that
    // follows it, so the content-loss fix is verified end-to-end without
    // needing a process or a database.

    #[test]
    fn test_passthrough_shown_includes_stdout_when_stderr_empty() {
        let stdout = "some captured stdout output that failed all parse tiers";
        let stderr = "";
        let raw = format!("{}\n{}", stdout, stderr);

        let filtered = truncate_passthrough(&raw);
        let shown = crate::core::runner::emit_guarded(&filtered, None, &raw);

        assert!(shown.contains(stdout));
    }

    #[test]
    fn test_passthrough_shown_includes_stderr_when_stdout_empty() {
        // Regression: the old code truncated `result.stdout` alone inside
        // PlaywrightParser::parse, so an empty stdout with a real failure
        // reported only on stderr produced NO visible output at all.
        let stdout = "";
        let stderr = "Error: browser launch failed with exit code 1";
        let raw = format!("{}\n{}", stdout, stderr);

        let filtered = truncate_passthrough(&raw);
        let shown = crate::core::runner::emit_guarded(&filtered, None, &raw);

        assert!(shown.contains(stderr));
    }

    #[test]
    fn test_passthrough_shown_empty_when_both_streams_empty() {
        let stdout = "";
        let stderr = "";
        let raw = format!("{}\n{}", stdout, stderr);

        let filtered = truncate_passthrough(&raw);
        let shown = crate::core::runner::emit_guarded(&filtered, None, &raw);

        // Nothing to show — don't force fake non-empty content.
        assert!(shown.trim().is_empty());
    }

    #[test]
    fn test_passthrough_shown_truncated_but_keeps_tee_hint() {
        let max_chars = crate::core::config::limits().passthrough_max_chars;
        let stdout = "x".repeat(max_chars + 500);
        let stderr = String::new();
        let raw = format!("{}\n{}", stdout, stderr);

        let filtered = truncate_passthrough(&raw);
        let hint = Some("[RTK:TEE] full output saved to /tmp/playwright-abc.log");
        let shown = crate::core::runner::emit_guarded(&filtered, hint, &raw);

        assert!(
            shown.len() < raw.len(),
            "expected truncation to shrink output"
        );
        assert!(
            shown.contains("[RTK:TEE]"),
            "tee hint must survive the guard"
        );
    }

    #[test]
    fn test_playwright_parser_with_dotenv_and_console_prefix() {
        let input = concat!(
            "[dotenv@16.4.5] injecting env (5) from .env\n",
            "console.log(\"booting {app}\")\n",
            include_str!("../../../tests/fixtures/playwright_test_reporter_json_raw.json"),
        );
        let result = PlaywrightParser::parse(input);
        assert_eq!(
            result.tier(),
            1,
            "noisy stdout prefix must still parse Tier 1"
        );
        let data = result.unwrap();
        assert_eq!(data.passed, 1);
        assert_eq!(data.failed, 1);
        assert_eq!(data.failures.len(), 1);
        assert_eq!(data.failures[0].test_name, "fails");
    }

    #[test]
    fn test_playwright_parser_with_json_log_line_and_trailing_logs() {
        let input = concat!(
            "{\"level\":\"info\",\"msg\":\"server listening\"}\n",
            "warning: unclosed {\n",
            include_str!("../../../tests/fixtures/playwright_test_reporter_json_raw.json"),
            "\nglobalTeardown complete\n",
        );
        let result = PlaywrightParser::parse(input);
        assert_eq!(
            result.tier(),
            1,
            "must skip non-playwright JSON log and trailing text"
        );
        let data = result.unwrap();
        assert_eq!(data.passed, 1);
        assert_eq!(data.failed, 1);
    }

    #[test]
    fn test_playwright_parser_with_inline_prefix_before_json() {
        let input = r#"webServer ready {"stats":{"expected":2,"unexpected":0,"skipped":1,"duration":123.4},"suites":[]}"#;
        let result = PlaywrightParser::parse(input);
        assert_eq!(
            result.tier(),
            1,
            "inline prefix before JSON must parse Tier 1"
        );
        let data = result.unwrap();
        assert_eq!(data.passed, 2);
        assert_eq!(data.skipped, 1);
    }

    #[test]
    fn test_playwright_parser_with_top_level_errors() {
        let input = r#"{
            "config": {},
            "suites": [],
            "errors": [{"message": "SyntaxError: Unexpected token"}],
            "stats": {"expected": 0, "unexpected": 0, "skipped": 0, "duration": 15.0}
        }"#;
        let result = PlaywrightParser::parse(input);
        assert_eq!(result.tier(), 1);
        let data = result.unwrap();
        assert_eq!(data.failed, 1);
        assert_eq!(data.failures.len(), 1);
        assert!(
            data.failures[0]
                .error_message
                .contains("SyntaxError: Unexpected token")
        );
    }

    #[test]
    fn test_playwright_test_grammar_matches_its_table() {
        crate::core::arg_tokenizer::assert_takes_value_table(
            &PLAYWRIGHT_TEST_GRAMMAR,
            &[
                (
                    arg_tokenizer::TokenKind::Long,
                    &[
                        "config",
                        "grep",
                        "grep-invert",
                        "max-failures",
                        "output",
                        "project",
                        "repeat-each",
                        "reporter",
                        "retries",
                        "shard",
                        "timeout",
                        "global-timeout",
                        "trace",
                        "tsconfig",
                        "ui-host",
                        "ui-port",
                        "update-source-method",
                        "workers",
                    ],
                    Some(ValueSpec::value()),
                ),
                (
                    arg_tokenizer::TokenKind::Short,
                    &["c", "g", "j"],
                    Some(ValueSpec::value()),
                ),
            ],
        );
    }

    #[test]
    fn test_playwright_invocation_injects_json_by_default_and_before_dashdash() {
        let to_args = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        let plain = playwright_invocation(&to_args(&["test", "tests/e2e/foo.spec.ts"]));
        assert!(!plain.passthrough);
        assert_eq!(
            plain.args,
            to_args(&["test", "tests/e2e/foo.spec.ts", "--reporter=json"])
        );

        let grep_value = playwright_invocation(&to_args(&[
            "test",
            "--grep",
            "--reporter",
            "tests/e2e/foo.spec.ts",
        ]));
        assert!(!grep_value.passthrough);
        assert_eq!(
            grep_value.args,
            to_args(&[
                "test",
                "--grep",
                "--reporter",
                "tests/e2e/foo.spec.ts",
                "--reporter=json",
            ])
        );

        let after_dd = playwright_invocation(&to_args(&[
            "test",
            "tests/e2e/foo.spec.ts",
            "--",
            "--reporter=list",
        ]));
        assert!(!after_dd.passthrough);
        assert_eq!(
            after_dd.args,
            to_args(&[
                "test",
                "tests/e2e/foo.spec.ts",
                "--reporter=json",
                "--",
                "--reporter=list",
            ])
        );
    }

    #[test]
    fn test_playwright_invocation_preserves_explicit_reporter_and_non_test_subcommands() {
        let to_args = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        for argv in [
            vec!["test", "tests/e2e/foo.spec.ts", "--reporter=list"],
            vec!["test", "tests/e2e/foo.spec.ts", "--reporter", "list"],
            vec!["test", "--reporter=dot"],
            vec!["show-report"],
        ] {
            let expected = to_args(&argv);
            let inv = playwright_invocation(&expected);
            assert!(inv.passthrough, "expected passthrough for {argv:?}");
            assert_eq!(inv.args, expected);
        }
    }

    #[test]
    fn test_format_explicit_reporter_passthrough_and_truncation_hint() {
        let short = "  ✓  1 foo.spec.ts:1:1 › passes (50ms)\n  1 passed (1.0s)\n";
        let formatted = format_playwright_output(short, short, true, 0);
        assert!(!formatted.is_parse_failure);
        assert!(!formatted.truncated);
        let rendered = render_playwright_output_with_hints(
            &formatted,
            short,
            true,
            1,
            |_, _| panic!("force_tee_hint must not run when untruncated"),
            |_, _, _| panic!("tee_and_hint must not run on explicit passthrough"),
        );
        assert_eq!(rendered, short);

        let long = "  ✓  1 foo.spec.ts:1:1 › passes (50ms)\n".repeat(40);
        let trunc = format_explicit_passthrough(&long, 120);
        assert!(trunc.truncated);
        assert!(!trunc.is_parse_failure);
        let rendered_trunc = render_playwright_output_with_hints(
            &trunc,
            &long,
            true,
            0,
            |raw, label| {
                assert_eq!(raw, long);
                assert_eq!(label, "playwright");
                Some("[full output: rtk recall abc]".to_string())
            },
            |_, _, _| panic!("tee_and_hint must not override force_tee_hint"),
        );
        assert!(rendered_trunc.contains("[RTK:PASSTHROUGH] Output truncated"));
        assert!(rendered_trunc.contains("[full output: rtk recall abc]"));
    }

    #[test]
    fn test_playwright_parser_attempt_singular_error_fallback() {
        let input = r#"{
            "stats": {"expected": 0, "unexpected": 1, "skipped": 0, "duration": 200.0},
            "suites": [{
                "title": "a.spec.ts",
                "specs": [{
                    "title": "crashes",
                    "ok": false,
                    "tests": [{
                        "status": "unexpected",
                        "results": [{
                            "status": "failed",
                            "errors": [],
                            "error": {"message": "Timeout 30000ms exceeded"}
                        }]
                    }]
                }]
            }]
        }"#;
        let result = PlaywrightParser::parse(input);
        assert_eq!(result.tier(), 1);
        let data = result.unwrap();
        assert_eq!(data.failures[0].error_message, "Timeout 30000ms exceeded");
    }

    #[test]
    fn test_playwright_parser_inline_prefix_before_real_fixture() {
        let input = concat!(
            "\x1b[0mwebServer ready ",
            include_str!("../../../tests/fixtures/playwright_test_reporter_json_raw.json"),
        );
        let result = PlaywrightParser::parse(input);
        assert_eq!(
            result.tier(),
            1,
            "inline prefix before real deeply-nested fixture must parse Tier 1"
        );
        let data = result.unwrap();
        assert_eq!(data.passed, 1);
        assert_eq!(data.failed, 1);
    }

    #[test]
    fn test_playwright_parser_unclosed_braces_and_many_stats_stays_linear() {
        let input = format!("{}{}", "{ \"x\"\n".repeat(1000), "\"stats\"".repeat(10_000));
        let result = PlaywrightParser::parse(&input);
        assert_eq!(result.tier(), 3);
    }

    #[test]
    fn test_parse_failure_truncated_on_zero_exit_preserves_recall_hint() {
        let max_chars = crate::core::config::limits().passthrough_max_chars;
        let long = "unparseable output line\n".repeat((max_chars / 20) + 20);
        let formatted = format_playwright_output(&long, &long, false, 0);
        assert!(formatted.is_parse_failure);
        assert!(formatted.truncated);
        let rendered = render_playwright_output_with_hints(
            &formatted,
            &long,
            false,
            0,
            |raw, label| {
                assert_eq!(raw, long);
                assert_eq!(label, "playwright");
                Some("[full output: rtk recall xyz]".to_string())
            },
            |_, _, _| panic!("tee_and_hint must not override truncated force_tee_hint"),
        );
        assert!(rendered.contains("[RTK:PASSTHROUGH] Output truncated"));
        assert!(rendered.contains("[full output: rtk recall xyz]"));
    }
}
