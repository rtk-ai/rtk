//! Filter for `flutter test` output — strips loading & passing test noise,
//! deduplicates Flutter widget test exception boxes, and trims framework stack frames.

use crate::core::arg_tokenizer::{self, Dialect, Flag, Grammar, ValueSpec};
use crate::core::runner::{self, RunOptions};
use crate::core::tee;
use crate::core::tracking;
use crate::core::truncate::CAP_WARNINGS;
use crate::core::utils::{ChildArgExt, resolved_command, strip_ansi};
use anyhow::Result;
use regex::Regex;
use std::ffi::OsString;
use std::sync::LazyLock;

const MAX_FAILURES: usize = CAP_WARNINGS;
const MAX_STACK_FRAMES: usize = 3;
const MAX_COMPILE_ERROR_LINES: usize = 30;

// --- CLI Grammar (`flutter test --help`) ---

const HELP: Flag = Flag::pair("h", "help");
const VERBOSE: Flag = Flag::pair("v", "verbose");
const REPORTER: Flag = Flag::pair("r", "reporter").takes(ValueSpec::value());
const FILE_REPORTER: Flag = Flag::long("file-reporter").takes(ValueSpec::value());
const START_PAUSED: Flag = Flag::long("start-paused");

const DART_DEFINE: Flag = Flag::pair("D", "dart-define").takes(ValueSpec::value());
const DART_DEFINE_FROM_FILE: Flag = Flag::long("dart-define-from-file").takes(ValueSpec::value());
const DEVICE_USER: Flag = Flag::long("device-user").takes(ValueSpec::value());
const DEVICE_ID: Flag = Flag::pair("d", "device-id").takes(ValueSpec::value());
const FLAVOR: Flag = Flag::long("flavor").takes(ValueSpec::value());
const NAME: Flag = Flag::long("name").takes(ValueSpec::value());
const PLAIN_NAME: Flag = Flag::long("plain-name").takes(ValueSpec::value());
const TAGS: Flag = Flag::pair("t", "tags").takes(ValueSpec::value());
const EXCLUDE_TAGS: Flag = Flag::pair("x", "exclude-tags").takes(ValueSpec::value());
const COVERAGE_PATH: Flag = Flag::long("coverage-path").takes(ValueSpec::value());
const COVERAGE_PACKAGE: Flag = Flag::long("coverage-package").takes(ValueSpec::value());
const CONCURRENCY: Flag = Flag::pair("j", "concurrency").takes(ValueSpec::value());
const RANDOMIZE_SEED: Flag = Flag::long("test-randomize-ordering-seed").takes(ValueSpec::value());
const TOTAL_SHARDS: Flag = Flag::long("total-shards").takes(ValueSpec::value());
const SHARD_INDEX: Flag = Flag::long("shard-index").takes(ValueSpec::value());
const TIMEOUT: Flag = Flag::long("timeout").takes(ValueSpec::value());
const DDS_PORT: Flag = Flag::long("dds-port").takes(ValueSpec::value());

const TEST_GRAMMAR: Grammar = Grammar::new(
    Dialect::Posix,
    &[&[
        HELP,
        VERBOSE,
        REPORTER,
        FILE_REPORTER,
        START_PAUSED,
        DART_DEFINE,
        DART_DEFINE_FROM_FILE,
        DEVICE_USER,
        DEVICE_ID,
        FLAVOR,
        NAME,
        PLAIN_NAME,
        TAGS,
        EXCLUDE_TAGS,
        COVERAGE_PATH,
        COVERAGE_PACKAGE,
        CONCURRENCY,
        RANDOMIZE_SEED,
        TOTAL_SHARDS,
        SHARD_INDEX,
        TIMEOUT,
        DDS_PORT,
    ]],
);

fn should_passthrough(subcmd_args: &[String]) -> bool {
    let tokens = arg_tokenizer::tokenize_grammar(subcmd_args, &TEST_GRAMMAR);
    tokens.iter().any(|t| {
        matches!(
            t.flag(),
            Some(&HELP | &VERBOSE | &REPORTER | &FILE_REPORTER | &START_PAUSED)
        )
    })
}

pub fn run_test(raw_args: &[OsString], subcmd_args: &[String], verbose: u8) -> Result<i32> {
    run_test_for("flutter", raw_args, subcmd_args, verbose)
}

pub fn run_test_for(
    tool: &str,
    raw_args: &[OsString],
    subcmd_args: &[String],
    verbose: u8,
) -> Result<i32> {
    if should_passthrough(subcmd_args) {
        return runner::run_passthrough(tool, raw_args, verbose);
    }

    let mut cmd = resolved_command(tool);
    cmd.child_args(raw_args);
    let args_display = tracking::args_display(raw_args);
    let tee_label = if tool == "dart" {
        "dart-test-failures"
    } else {
        "flutter-test-failures"
    };
    runner::run_filtered_with_exit(
        cmd,
        tool,
        &args_display,
        filter_flutter_test_with_exit,
        RunOptions::with_tee(tee_label),
    )
}

// --- Output Parsing Regexes ---

static SUMMARY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\d{2}:\d{2}\s+\+\d+(?:\s+~\d+)?(?:\s+-\d+)?:\s+(All tests passed!|Some tests failed\.)$",
    )
    .unwrap()
});

static FAILURE_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d{2}:\d{2}\s+\+\d+(?:\s+~\d+)?\s+-\d+:\s+(.+?)\s+\[E\]$").unwrap()
});

static PROGRESS_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{2}:\d{2}\s+\+\d+(?:\s+~\d+)?(?:\s+-\d+)?:\s+").unwrap());

static PUB_NEWER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d+\s+packages?\s+have\s+newer\s+versions\s+incompatible").unwrap()
});

static WIDGET_FRAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^#\d+\s+(.+?)\s+\((.+)\)$").unwrap());

static DART_TEST_FRAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:(?:package|dart):|(?:test|lib)[/\\]).+").unwrap());

static COMPILE_LOC_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:lib|test|integration_test)[/\\].+\.dart:\d+:\d+:\s*Error:").unwrap()
});

#[derive(Debug, Default)]
struct WidgetException {
    test_name: Option<String>,
    details: Vec<String>,
    user_frames: Vec<String>,
    first_frame: Option<String>,
}

#[derive(Debug)]
struct FailureBlock {
    header: String,
    details: Vec<String>,
    user_frames: Vec<String>,
    first_frame: Option<String>,
}

impl FailureBlock {
    fn format(&self) -> String {
        let mut out = String::new();
        out.push_str(&self.header);
        for d in &self.details {
            out.push('\n');
            out.push_str("  ");
            out.push_str(d);
        }
        let frames: Vec<&String> = if !self.user_frames.is_empty() {
            self.user_frames.iter().take(MAX_STACK_FRAMES).collect()
        } else {
            self.first_frame.iter().collect()
        };
        for f in frames {
            out.push('\n');
            out.push_str("  ");
            out.push_str(f);
        }
        out
    }
}

fn is_framework_frame(frame: &str) -> bool {
    let trimmed = frame.trim();
    trimmed.starts_with("package:flutter/")
        || trimmed.starts_with("package:flutter_test/")
        || trimmed.starts_with("package:matcher")
        || trimmed.starts_with("package:test_api/")
        || trimmed.starts_with("package:stack_trace/")
        || trimmed.starts_with("dart:")
        || trimmed == "<asynchronous suspension>"
        || trimmed.starts_with("(elided ")
}

fn shorten_file_uri(loc: &str) -> String {
    let normalized = loc.replace('\\', "/");
    let stripped = normalized.strip_prefix("file:///").unwrap_or(&normalized);
    for marker in ["/test/", "/lib/", "/integration_test/"] {
        if let Some(pos) = stripped.rfind(marker) {
            return stripped[pos + 1..].to_string();
        }
    }
    stripped.to_string()
}

fn normalize_dart_frame(line: &str) -> String {
    // Collapse multiple spaces between location and symbol into two spaces,
    // and normalize backslashes in relative paths.
    let trimmed = line.trim();
    let mut parts = trimmed.splitn(2, "  ");
    let left = parts.next().unwrap_or(trimmed).replace('\\', "/");
    if let Some(rest) = parts.next() {
        let sym = rest.trim();
        if sym.is_empty() {
            left
        } else {
            format!("{left}  {sym}")
        }
    } else {
        left
    }
}

fn is_pub_preamble(trimmed: &str) -> bool {
    trimmed == "Resolving dependencies..."
        || trimmed == "Downloading packages..."
        || trimmed == "Got dependencies!"
        || PUB_NEWER_RE.is_match(trimmed)
        || trimmed.starts_with("Try `flutter pub outdated`")
}

fn is_widget_box_start(trimmed: &str) -> bool {
    trimmed.contains("EXCEPTION CAUGHT BY FLUTTER TEST FRAMEWORK")
}

fn is_widget_box_end(trimmed: &str) -> bool {
    trimmed.chars().count() >= 10 && trimmed.chars().all(|c| c == '═')
}

/// Filter raw `flutter test` output (from piped `expanded` reporter or `compact` `\r` output).
#[cfg(test)]
pub fn filter_flutter_test(raw: &str) -> String {
    filter_flutter_test_with_exit(raw, 0)
}

pub fn filter_flutter_test_with_exit(raw: &str, exit_code: i32) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }

    let cleaned = strip_ansi(raw).replace("\r\n", "\n");
    let mut lines: Vec<&str> = Vec::new();
    for raw_line in cleaned.split('\n') {
        if raw_line.contains('\r') {
            for part in raw_line.split('\r') {
                let p = part.trim_end();
                if !p.is_empty() {
                    lines.push(p);
                }
            }
        } else {
            lines.push(raw_line.trim_end());
        }
    }

    let mut summary_line: Option<String> = None;
    let mut failures: Vec<FailureBlock> = Vec::new();
    let mut compile_errors: Vec<String> = Vec::new();
    let mut pending_widget_exc: Option<WidgetException> = None;
    let mut saw_flutter_test_line = false;

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() || is_pub_preamble(trimmed) {
            i += 1;
            continue;
        }

        if trimmed.starts_with("To run this test again:") {
            i += 1;
            continue;
        }

        if SUMMARY_RE.is_match(trimmed) {
            saw_flutter_test_line = true;
            summary_line = Some(trimmed.to_string());
            i += 1;
            continue;
        }

        // Widget test exception box
        if is_widget_box_start(trimmed) {
            saw_flutter_test_line = true;
            let mut exc = WidgetException::default();
            let mut in_stack = false;
            let mut expect_test_desc = false;
            let mut saw_header_line = false;
            i += 1;
            while i < lines.len() {
                let bline = lines[i].trim();
                if is_widget_box_end(bline) {
                    i += 1;
                    break;
                }
                if expect_test_desc {
                    if !bline.is_empty() {
                        exc.test_name = Some(bline.to_string());
                    }
                    expect_test_desc = false;
                    i += 1;
                    continue;
                }
                if bline == "The test description was:" {
                    expect_test_desc = true;
                    in_stack = false;
                    i += 1;
                    continue;
                }
                if bline.starts_with("When the exception was thrown, this was the stack:") {
                    in_stack = true;
                    i += 1;
                    continue;
                }
                if bline.starts_with("This was caught by the test expectation") {
                    in_stack = false;
                    i += 1;
                    continue;
                }
                if in_stack {
                    if let Some(caps) = WIDGET_FRAME_RE.captures(bline) {
                        let sym = caps.get(1).map_or("", |m| m.as_str()).trim();
                        let loc = caps.get(2).map_or("", |m| m.as_str()).trim();
                        if !is_framework_frame(loc) {
                            let short = format!("{}  {}", shorten_file_uri(loc), sym);
                            if exc.first_frame.is_none() {
                                exc.first_frame = Some(short.clone());
                            }
                            exc.user_frames.push(short);
                        } else if exc.first_frame.is_none() {
                            exc.first_frame = Some(format!("{loc}  {sym}"));
                        }
                    }
                } else if !bline.is_empty() {
                    if !saw_header_line
                        && bline.starts_with("The following ")
                        && bline.ends_with("was thrown running a test:")
                    {
                        saw_header_line = true;
                    } else if !bline.starts_with("file:///") {
                        exc.details.push(bline.to_string());
                    }
                }
                i += 1;
            }
            pending_widget_exc = Some(exc);
            continue;
        }

        // Failure block `[E]`
        if let Some(caps) = FAILURE_HEADER_RE.captures(trimmed) {
            saw_flutter_test_line = true;
            let test_name = caps.get(1).map_or("", |m| m.as_str()).trim().to_string();
            let mut block = FailureBlock {
                header: trimmed.to_string(),
                details: Vec::new(),
                user_frames: Vec::new(),
                first_frame: None,
            };

            // Attach pending widget exception if it belongs to this test
            let merged_widget = if let Some(exc) = pending_widget_exc.take() {
                let matches_test = match exc.test_name.as_deref() {
                    None => true,
                    Some(desc) => test_name == desc || test_name.ends_with(&format!(": {desc}")),
                };
                if matches_test {
                    block.details.extend(exc.details);
                    block.user_frames.extend(exc.user_frames);
                    if block.first_frame.is_none() {
                        block.first_frame = exc.first_frame;
                    }
                    true
                } else {
                    pending_widget_exc = Some(exc);
                    false
                }
            } else {
                false
            };

            i += 1;
            let mut skipping_inline_diff = false;
            while i < lines.len() {
                let fline = lines[i];
                let ftrim = fline.trim();

                if ftrim.starts_with("To run this test again:") {
                    i += 1;
                    break;
                }
                if SUMMARY_RE.is_match(ftrim)
                    || FAILURE_HEADER_RE.is_match(ftrim)
                    || PROGRESS_LINE_RE.is_match(ftrim)
                    || is_widget_box_start(ftrim)
                {
                    break;
                }
                if ftrim.is_empty() {
                    skipping_inline_diff = false;
                    i += 1;
                    continue;
                }
                if merged_widget
                    && (ftrim == "Test failed. See exception logs above."
                        || ftrim.starts_with("The test description was:"))
                {
                    i += 1;
                    continue;
                }

                // Detect stack frames inside `[E]` block
                if DART_TEST_FRAME_RE.is_match(ftrim) {
                    skipping_inline_diff = false;
                    if !is_framework_frame(ftrim) {
                        let norm = normalize_dart_frame(ftrim);
                        if block.first_frame.is_none() {
                            block.first_frame = Some(norm.clone());
                        }
                        block.user_frames.push(norm);
                    } else if block.first_frame.is_none() {
                        block.first_frame = Some(normalize_dart_frame(ftrim));
                    }
                    i += 1;
                    continue;
                }

                // Compact Dart's verbose multi-line string diff under `Which: is different.`
                if ftrim == "Which: is different." {
                    block.details.push(ftrim.to_string());
                    skipping_inline_diff = true;
                    i += 1;
                    continue;
                }
                if skipping_inline_diff {
                    if ftrim.starts_with("Differ at offset") {
                        if let Some(last) = block.details.last_mut()
                            && last == "Which: is different."
                        {
                            *last = format!("Which: is different. {ftrim}");
                        } else {
                            block.details.push(ftrim.to_string());
                        }
                        skipping_inline_diff = false;
                    }
                    // Skip the repeated `Expected: ...`, `Actual: ...`, `^` caret lines
                    i += 1;
                    continue;
                }

                block.details.push(ftrim.to_string());
                i += 1;
            }

            failures.push(block);
            continue;
        }

        // Passing / loading progress line
        if PROGRESS_LINE_RE.is_match(trimmed) {
            saw_flutter_test_line = true;
            i += 1;
            continue;
        }

        // Compile / load errors before tests run
        if trimmed.starts_with("Error:")
            || trimmed.starts_with("Failed to load ")
            || COMPILE_LOC_RE.is_match(trimmed)
        {
            compile_errors.push(trimmed.to_string());
            i += 1;
            continue;
        }

        i += 1;
    }

    // If we didn't recognize any Flutter test structure and have no compile errors,
    // never swallow unknown output (Never Block principle).
    if !saw_flutter_test_line && compile_errors.is_empty() {
        return raw.trim().to_string();
    }

    let mut sections: Vec<String> = Vec::new();

    if !compile_errors.is_empty() {
        let total_ce = compile_errors.len();
        let shown = compile_errors
            .iter()
            .take(MAX_COMPILE_ERROR_LINES)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        sections.push(shown);
        if total_ce > MAX_COMPILE_ERROR_LINES {
            sections.push(format!(
                "... (+{} more compile error lines)",
                total_ce - MAX_COMPILE_ERROR_LINES
            ));
        }
    }

    if !failures.is_empty() {
        let formatted_all: Vec<String> = failures.iter().map(FailureBlock::format).collect();
        let total = formatted_all.len();
        if total > MAX_FAILURES {
            sections.push(formatted_all[..MAX_FAILURES].join("\n"));
            sections.push(format!("... (+{} more failures)", total - MAX_FAILURES));
            if exit_code == 0
                && let Some(hint) =
                    tee::force_tee_hint(&formatted_all.join("\n"), "flutter-test-failures")
            {
                sections.push(hint);
            }
        } else {
            sections.push(formatted_all.join("\n"));
        }
    }

    if let Some(summary) = summary_line {
        sections.push(summary);
    }

    if sections.is_empty() {
        return raw.trim().to_string();
    }

    sections.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::arg_tokenizer::{TokenKind, assert_takes_value_table};
    use crate::core::tracking::estimate_tokens;

    const FIXTURE_PASS: &str =
        include_str!("../../../tests/fixtures/flutter/flutter_test_pass_raw.txt");
    const FIXTURE_FAIL: &str =
        include_str!("../../../tests/fixtures/flutter/flutter_test_fail_raw.txt");

    #[test]
    fn test_grammar_matches_its_table() {
        assert_takes_value_table(
            &TEST_GRAMMAR,
            &[
                (
                    TokenKind::Long,
                    &[
                        "reporter",
                        "file-reporter",
                        "dart-define",
                        "dart-define-from-file",
                        "device-user",
                        "device-id",
                        "flavor",
                        "name",
                        "plain-name",
                        "tags",
                        "exclude-tags",
                        "coverage-path",
                        "coverage-package",
                        "concurrency",
                        "test-randomize-ordering-seed",
                        "total-shards",
                        "shard-index",
                        "timeout",
                        "dds-port",
                    ],
                    Some(ValueSpec::value()),
                ),
                (TokenKind::Long, &["help", "verbose", "start-paused"], None),
                (
                    TokenKind::Short,
                    &["r", "D", "d", "t", "x", "j"],
                    Some(ValueSpec::value()),
                ),
                (TokenKind::Short, &["h", "v"], None),
            ],
        );
    }

    #[test]
    fn test_should_passthrough_flags() {
        assert!(should_passthrough(&["-h".into()]));
        assert!(should_passthrough(&["--help".into()]));
        assert!(should_passthrough(&["-v".into()]));
        assert!(should_passthrough(&["--verbose".into()]));
        assert!(should_passthrough(&["-r".into(), "json".into()]));
        assert!(should_passthrough(&["--reporter=expanded".into()]));
        assert!(should_passthrough(&[
            "--file-reporter=json:reports/tests.json".into()
        ]));
        assert!(should_passthrough(&["--start-paused".into()]));

        assert!(!should_passthrough(&[]));
        assert!(!should_passthrough(&[
            "--no-pub".into(),
            "test/widget_test.dart".into()
        ]));
        assert!(!should_passthrough(&[
            "--name".into(),
            "-v".into(),
            "--concurrency".into(),
            "4".into()
        ]));
    }

    #[test]
    fn test_filter_empty_and_unknown_fallback() {
        assert_eq!(filter_flutter_test(""), "");
        assert_eq!(filter_flutter_test("   \n\t\n"), "");

        let unknown = "Something unexpected happened on stderr";
        assert_eq!(filter_flutter_test(unknown), unknown);
    }

    #[test]
    fn test_filter_pass_fixture_and_savings() {
        let out = filter_flutter_test(FIXTURE_PASS);
        assert!(
            out.contains("All tests passed!"),
            "expected summary line in filtered pass output, got: {out}"
        );
        assert_eq!(
            out.lines().count(),
            1,
            "all-pass output should collapse to a single summary line, got:\n{out}"
        );

        let raw_tokens = estimate_tokens(FIXTURE_PASS);
        let out_tokens = estimate_tokens(&out);
        let savings = 100.0 * (1.0 - (out_tokens as f64 / raw_tokens as f64));
        assert!(
            savings >= 20.0,
            "expected >= 20% token savings on pass fixture, got {savings:.1}% ({raw_tokens} -> {out_tokens})"
        );
    }

    #[test]
    fn test_filter_fail_fixture_deduplicates_widget_and_saves_tokens() {
        let out = filter_flutter_test(FIXTURE_FAIL);

        // All 4 failure headers & summary preserved
        assert!(out.contains("sample assertion failure [E]"), "{out}");
        assert!(out.contains("sample thrown exception [E]"), "{out}");
        assert!(out.contains("sample async failure [E]"), "{out}");
        assert!(out.contains("sample widget failure [E]"), "{out}");
        assert!(out.contains("Some tests failed."), "{out}");

        // Details and user stack frames preserved
        assert!(out.contains("Expected: '970421'"), "{out}");
        assert!(out.contains("Differ at offset 5"), "{out}");
        assert!(
            out.contains("Bad state: Database connection failed"),
            "{out}"
        );
        assert!(
            out.contains("_TextWidgetFinder:<Found 0 widgets with text \"World\": []>"),
            "{out}"
        );

        // Noise stripped
        assert!(!out.contains("To run this test again:"), "{out}");
        assert!(!out.contains("package:matcher"), "{out}");
        assert!(!out.contains("package:flutter_test/"), "{out}");
        assert!(
            !out.contains("Test failed. See exception logs above."),
            "{out}"
        );
        assert!(
            !out.contains("EXCEPTION CAUGHT BY FLUTTER TEST FRAMEWORK"),
            "{out}"
        );
        assert!(!out.contains("loading "), "{out}");

        let raw_tokens = estimate_tokens(FIXTURE_FAIL);
        let out_tokens = estimate_tokens(&out);
        let savings = 100.0 * (1.0 - (out_tokens as f64 / raw_tokens as f64));
        assert!(
            savings >= 20.0,
            "expected >= 20% token savings on fail fixture, got {savings:.1}% ({raw_tokens} -> {out_tokens})"
        );
    }

    #[test]
    fn test_filter_ansi_and_carriage_return_compact_output() {
        let raw = "\x1b[32m00:00 +0: loading test/a_test.dart\x1b[0m\r\
                   \x1b[32m00:01 +1: first test\x1b[0m\r\
                   \x1b[32m00:02 +2: All tests passed!\x1b[0m   \n";
        let out = filter_flutter_test(raw);
        assert_eq!(out, "00:02 +2: All tests passed!");
    }

    #[test]
    fn test_filter_preserves_compile_errors() {
        let raw = "\
00:00 +0: loading test/broken_test.dart
lib/app.dart:12:5: Error: Undefined name 'foo'.
Error: Failed to compile application for test.
00:01 +0 -1: loading test/broken_test.dart [E]
  Failed to load \"test/broken_test.dart\": Compilation failed
00:01 +0 -1: Some tests failed.
";
        let out = filter_flutter_test(raw);
        assert!(
            out.contains("lib/app.dart:12:5: Error: Undefined name 'foo'."),
            "{out}"
        );
        assert!(
            out.contains("Error: Failed to compile application for test."),
            "{out}"
        );
        assert!(out.contains("Some tests failed."), "{out}");
    }

    #[test]
    fn test_filter_caps_excessive_failures() {
        let mut raw = String::new();
        for idx in 1..=15 {
            raw.push_str(&format!(
                "00:01 +0 -{idx}: failing test #{idx} [E]\n  Expected: <1>\n    Actual: <2>\n  test/many_test.dart {idx}:5  main.<fn>\nTo run this test again: dart test\n"
            ));
        }
        raw.push_str("00:01 +0 -15: Some tests failed.\n");

        let out = filter_flutter_test(&raw);
        assert!(out.contains("failing test #1 [E]"), "{out}");
        assert!(out.contains("failing test #10 [E]"), "{out}");
        assert!(!out.contains("failing test #11 [E]"), "{out}");
        assert!(out.contains("... (+5 more failures)"), "{out}");
        assert!(out.contains("Some tests failed."), "{out}");
    }
}
