//! Filter for `dart run build_runner build` and `flutter pub run build_runner build`.
//!
//! Supports both modern `build_runner` 2.5+ / AOT output (`0s <builder> on N inputs`,
//! `W ...`, `E ...`, `Built with build_runner/...`) and classic `build_runner` <= 2.4
//! output (`[INFO]`, `[WARNING]`, `[SEVERE]`, `[INFO] Succeeded after ...`).

use crate::core::arg_tokenizer::{self, Dialect, Flag, Grammar, ValueSpec};
use crate::core::guard;
use crate::core::runner::{self, RunOptions};
use crate::core::tee;
use crate::core::tracking;
use crate::core::truncate::{CAP_ERRORS, CAP_WARNINGS};
use crate::core::utils::{ChildArgExt, resolved_command, strip_ansi};
use anyhow::Result;
use regex::Regex;
use std::collections::HashSet;
use std::ffi::OsString;
use std::sync::LazyLock;

const MAX_WARNINGS: usize = CAP_WARNINGS;
const MAX_ERRORS: usize = CAP_ERRORS;
const MAX_STACK_FRAMES: usize = 5;

// --- CLI Grammar (`dart run build_runner build --help`) ---

const HELP: Flag = Flag::pair("h", "help");
const VERBOSE: Flag = Flag::pair("v", "verbose");

// Value flags
const CONFIG: Flag = Flag::pair("c", "config").takes(ValueSpec::value());
const DEFINE: Flag = Flag::long("define").takes(ValueSpec::value());
const BUILD_FILTER: Flag = Flag::long("build-filter").takes(ValueSpec::value());
const OUTPUT: Flag = Flag::pair("o", "output").takes(ValueSpec::value());
const LOG_PERFORMANCE: Flag = Flag::long("log-performance").takes(ValueSpec::value());
const SYMLINK_DIR: Flag = Flag::long("symlink-dir").takes(ValueSpec::value());

// Boolean flags
const DELETE_CONFLICTING_OUTPUTS: Flag = Flag::pair("d", "delete-conflicting-outputs");
const RELEASE: Flag = Flag::pair("r", "release");
const FAIL_ON_SEVERE: Flag = Flag::long("fail-on-severe");
const NO_FAIL_ON_SEVERE: Flag = Flag::long("no-fail-on-severe");
const LOW_RESOURCES_MODE: Flag = Flag::long("low-resources-mode");
const SKIP_BUILD_SCRIPT_CHECK: Flag = Flag::long("skip-build-script-check");
const TRACK_PERFORMANCE: Flag = Flag::long("track-performance");

const BUILD_RUNNER_GRAMMAR: Grammar = Grammar::new(
    Dialect::Posix,
    &[&[
        HELP,
        VERBOSE,
        CONFIG,
        DEFINE,
        BUILD_FILTER,
        OUTPUT,
        LOG_PERFORMANCE,
        SYMLINK_DIR,
        DELETE_CONFLICTING_OUTPUTS,
        RELEASE,
        FAIL_ON_SEVERE,
        NO_FAIL_ON_SEVERE,
        LOW_RESOURCES_MODE,
        SKIP_BUILD_SCRIPT_CHECK,
        TRACK_PERFORMANCE,
    ]],
);

fn should_passthrough(subcmd_args: &[String]) -> bool {
    let tokens = arg_tokenizer::tokenize_grammar(subcmd_args, &BUILD_RUNNER_GRAMMAR);
    tokens
        .iter()
        .any(|t| matches!(t.flag(), Some(&HELP | &VERBOSE)))
}

pub fn run_build_runner(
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
    runner::run_filtered_with_exit(
        cmd,
        tool,
        &args_display,
        filter_build_runner_with_exit,
        RunOptions::with_tee("dart-build-runner"),
    )
}

// --- Output Parsing ---

/// Modern build_runner 2.5+ progress ticker:
/// `  6s drift_dev on 188 inputs: 10 output; spent 4s analyzing; lib/...`
static MODERN_PROGRESS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d+(?:\.\d+)?(?:ms|s|m)\s+\S+\s+on\s+\d+\s+inputs\b").unwrap());

/// Modern build_runner summary line:
/// `  Built with build_runner/aot in 47s; wrote 91 outputs.`
/// `  Failed to build with build_runner/aot in 4s.`
static MODERN_SUMMARY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:Built|Failed to build)\s+with\s+build_runner\b.*$").unwrap());

/// Classic build_runner <= 2.4 summary line:
/// `[INFO] Succeeded after 14.2s with 48 outputs (320 actions)`
static CLASSIC_SUCCEEDED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[INFO\]\s+(Succeeded after .+)$").unwrap());

/// Classic build_runner <= 2.4 info chatter:
static CLASSIC_INFO_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\[INFO\]\s+").unwrap());

static STACK_FRAME_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#\d+\s+").unwrap());

fn collapse_cr(line: &str) -> &str {
    let trimmed = line.trim_end_matches('\r');
    match trimmed.rfind('\r') {
        Some(idx) => {
            let tail = &trimmed[idx + 1..];
            if tail.trim().is_empty() {
                trimmed[..idx].trim_end_matches('\r')
            } else {
                tail
            }
        }
        None => trimmed,
    }
}

fn is_indented_continuation(line: &str) -> bool {
    line.starts_with("  ") || line.starts_with('\t')
}

pub fn filter_build_runner_with_exit(raw: &str, exit_code: i32) -> String {
    let clean = strip_ansi(raw);
    if clean.trim().is_empty() {
        return String::new();
    }

    let lines: Vec<&str> = clean.split('\n').map(collapse_cr).collect();

    let mut summary_line: Option<String> = None;
    let mut warnings: Vec<String> = Vec::new();
    let mut seen_warnings: HashSet<String> = HashSet::new();
    let mut errors: Vec<String> = Vec::new();
    let mut saw_build_runner_signal = false;

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Modern summary line
        if MODERN_SUMMARY_RE.is_match(trimmed) {
            saw_build_runner_signal = true;
            summary_line = Some(trimmed.to_string());
            i += 1;
            continue;
        }

        // Classic summary line
        if let Some(caps) = CLASSIC_SUCCEEDED_RE.captures(trimmed) {
            saw_build_runner_signal = true;
            summary_line = Some(format!("build_runner: {}", caps[1].trim()));
            i += 1;
            continue;
        }

        // Modern progress ticker
        if MODERN_PROGRESS_RE.is_match(trimmed) {
            saw_build_runner_signal = true;
            i += 1;
            continue;
        }

        // Classic [INFO] chatter (except Succeeded, handled above)
        if CLASSIC_INFO_RE.is_match(trimmed) {
            saw_build_runner_signal = true;
            i += 1;
            continue;
        }

        // Modern warning block (`W ...`) or classic `[WARNING] ...`
        if trimmed.starts_with("W ") || trimmed.starts_with("[WARNING]") {
            saw_build_runner_signal = true;
            let mut block = vec![trimmed.to_string()];
            i += 1;
            while i < lines.len() {
                let next = lines[i];
                let next_trimmed = next.trim();
                if next_trimmed.is_empty()
                    || MODERN_PROGRESS_RE.is_match(next_trimmed)
                    || MODERN_SUMMARY_RE.is_match(next_trimmed)
                    || next_trimmed.starts_with("W ")
                    || next_trimmed.starts_with("E ")
                    || next_trimmed.starts_with("[INFO]")
                    || next_trimmed.starts_with("[WARNING]")
                    || next_trimmed.starts_with("[SEVERE]")
                {
                    break;
                }
                if is_indented_continuation(next) {
                    block.push(format!("  {next_trimmed}"));
                    i += 1;
                } else {
                    break;
                }
            }
            let joined = block.join("\n");
            if seen_warnings.insert(joined.clone()) {
                warnings.push(joined);
            }
            continue;
        }

        // Modern error block (`E ...`) or classic `[SEVERE] ...`
        if trimmed.starts_with("E ") || trimmed.starts_with("[SEVERE]") {
            saw_build_runner_signal = true;
            let mut block = vec![trimmed.to_string()];
            let mut stack_count = 0usize;
            i += 1;
            while i < lines.len() {
                let next = lines[i];
                let next_trimmed = next.trim();
                if next_trimmed.is_empty()
                    || MODERN_PROGRESS_RE.is_match(next_trimmed)
                    || MODERN_SUMMARY_RE.is_match(next_trimmed)
                    || next_trimmed.starts_with("W ")
                    || next_trimmed.starts_with("E ")
                    || next_trimmed.starts_with("[INFO]")
                    || next_trimmed.starts_with("[WARNING]")
                    || next_trimmed.starts_with("[SEVERE]")
                {
                    break;
                }
                if STACK_FRAME_RE.is_match(next_trimmed) {
                    stack_count += 1;
                    if stack_count <= MAX_STACK_FRAMES {
                        block.push(format!("  {next_trimmed}"));
                    }
                    i += 1;
                    continue;
                }
                if next_trimmed == "<asynchronous suspension>" {
                    i += 1;
                    continue;
                }
                if is_indented_continuation(next)
                    || next_trimmed.contains("--delete-conflicting-outputs")
                {
                    block.push(format!("  {next_trimmed}"));
                    i += 1;
                } else {
                    break;
                }
            }
            errors.push(block.join("\n"));
            continue;
        }

        // Unhandled exception / Dart frontend_server crash block
        if trimmed.starts_with("Unhandled exception:")
            || trimmed.starts_with("Crash when compiling:")
        {
            let mut block = vec![trimmed.to_string()];
            let mut stack_count = 0usize;
            i += 1;
            while i < lines.len() {
                let next_trimmed = lines[i].trim();
                if MODERN_SUMMARY_RE.is_match(next_trimmed)
                    || MODERN_PROGRESS_RE.is_match(next_trimmed)
                    || next_trimmed.starts_with("[INFO]")
                    || next_trimmed.starts_with("[SEVERE]")
                {
                    break;
                }
                if next_trimmed.is_empty() || next_trimmed == "<asynchronous suspension>" {
                    i += 1;
                    continue;
                }
                if STACK_FRAME_RE.is_match(next_trimmed) {
                    stack_count += 1;
                    if stack_count <= MAX_STACK_FRAMES {
                        block.push(format!("  {next_trimmed}"));
                    }
                    i += 1;
                    continue;
                }
                block.push(next_trimmed.to_string());
                i += 1;
            }
            // If build_runner still succeeded (exit_code == 0, e.g. Dart SDK AOT fallback),
            // drop the noisy frontend_server crash trace so the agent gets a clean result.
            if exit_code != 0 {
                errors.push(block.join("\n"));
            }
            continue;
        }

        if exit_code != 0 {
            errors.push(trimmed.to_string());
        }
        i += 1;
    }

    if !saw_build_runner_signal && errors.is_empty() {
        return clean.trim().to_string();
    }

    let mut out: Vec<String> = Vec::new();

    if !warnings.is_empty() {
        let shown = warnings.len().min(MAX_WARNINGS);
        for w in &warnings[..shown] {
            out.push(w.clone());
        }
        if warnings.len() > MAX_WARNINGS {
            out.push(format!(
                "... (+{} more warnings)",
                warnings.len() - MAX_WARNINGS
            ));
            if exit_code == 0
                && let Some(hint) = tee::force_tee_hint(&warnings.join("\n"), "dart-build-runner")
            {
                out.push(hint);
            }
        }
    }

    if !errors.is_empty() {
        let shown = errors.len().min(MAX_ERRORS);
        for e in &errors[..shown] {
            out.push(e.clone());
        }
        if errors.len() > MAX_ERRORS {
            out.push(format!("... (+{} more errors)", errors.len() - MAX_ERRORS));
        }
    }

    if let Some(summary) = summary_line {
        out.push(summary);
    }

    if out.is_empty() {
        return clean.trim().to_string();
    }

    let result = out.join("\n");
    guard::never_worse(raw, &result).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::arg_tokenizer::{TokenKind, assert_takes_value_table};
    use crate::core::tracking::estimate_tokens;

    const BUILD_RUNNER_RAW: &str =
        include_str!("../../../tests/fixtures/flutter/dart_build_runner_raw.txt");

    fn to_strings(slice: &[&str]) -> Vec<String> {
        slice.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_build_runner_grammar_matches_its_table() {
        assert_takes_value_table(
            &BUILD_RUNNER_GRAMMAR,
            &[
                (TokenKind::Short, &["c", "o"], Some(ValueSpec::value())),
                (
                    TokenKind::Long,
                    &[
                        "config",
                        "define",
                        "build-filter",
                        "output",
                        "log-performance",
                        "symlink-dir",
                    ],
                    Some(ValueSpec::value()),
                ),
                (TokenKind::Short, &["h", "v", "d", "r"], None),
                (
                    TokenKind::Long,
                    &[
                        "help",
                        "verbose",
                        "delete-conflicting-outputs",
                        "release",
                        "fail-on-severe",
                        "no-fail-on-severe",
                        "low-resources-mode",
                        "skip-build-script-check",
                        "track-performance",
                    ],
                    None,
                ),
            ],
        );
    }

    #[test]
    fn test_should_passthrough_on_help_and_verbose() {
        assert!(should_passthrough(&to_strings(&["-h"])));
        assert!(should_passthrough(&to_strings(&["--help"])));
        assert!(should_passthrough(&to_strings(&["-v"])));
        assert!(should_passthrough(&to_strings(&["--verbose"])));
        assert!(!should_passthrough(&to_strings(&[])));
        assert!(!should_passthrough(&to_strings(&[
            "--delete-conflicting-outputs",
            "-c",
            "prod",
        ])));
    }

    #[test]
    fn test_filter_build_runner_real_fixture_and_savings() {
        let out = filter_build_runner_with_exit(BUILD_RUNNER_RAW, 0);
        assert_eq!(
            out,
            "W These options have been removed and were ignored: --delete-conflicting-outputs\n\
             Built with build_runner/aot in 1s; wrote 0 outputs."
        );

        let raw_tokens = estimate_tokens(BUILD_RUNNER_RAW);
        let filtered_tokens = estimate_tokens(&out);
        let savings = 100.0 - (filtered_tokens as f64 / raw_tokens as f64) * 100.0;
        assert!(
            savings >= 20.0,
            "expected >= 20% token savings, got {:.1}% ({} -> {})",
            savings,
            raw_tokens,
            filtered_tokens
        );
    }

    #[test]
    fn test_filter_build_runner_dedups_modern_warnings() {
        let raw = "\
  6s drift_dev on 188 inputs: 10 output; spent 4s analyzing; lib/core/theme/app_colors.dart
W drift_dev on lib/core/database/app_database.dart:
  Duplicate orderings/filters detected for field \"settlementsRefs\".
W drift_dev on lib/core/database/app_database.dart:
  Duplicate orderings/filters detected for field \"settlementsRefs\".
  11s drift_dev on 188 inputs: 47 skipped, 90 output, 51 no-op; spent 8s analyzing
  0s source_gen:combining_builder on 94 inputs: 47 skipped, 1 output, 46 no-op
  Built with build_runner/aot in 47s; wrote 91 outputs.
";
        let out = filter_build_runner_with_exit(raw, 0);
        assert_eq!(
            out.matches("Duplicate orderings/filters detected").count(),
            1,
            "identical warning blocks should be deduplicated:\n{out}"
        );
        assert!(
            out.contains("Built with build_runner/aot in 47s; wrote 91 outputs."),
            "summary line must be kept:\n{out}"
        );
        assert!(
            !out.contains("188 inputs"),
            "progress lines must be stripped:\n{out}"
        );
    }

    #[test]
    fn test_filter_build_runner_classic_success_and_failure() {
        let ok_raw = "\
[INFO] Generating build script...
[INFO] Generating build script completed, took 312ms
[INFO] Reading cached asset graph...
[INFO] Checking for updates since last build...
[INFO] Running build...
[INFO] Running build completed, took 4.2s
[INFO] Caching finalized dependency graph...
[INFO] Succeeded after 4.3s with 12 outputs (48 actions)
";
        let ok_out = filter_build_runner_with_exit(ok_raw, 0);
        assert_eq!(
            ok_out,
            "build_runner: Succeeded after 4.3s with 12 outputs (48 actions)"
        );

        let fail_raw = "\
[INFO] Generating build script...
[INFO] Running build...
[SEVERE] Conflicting outputs were detected and the build is unable to prompt for permission to remove them.
  These outputs must be removed manually or the build can be run with `--delete-conflicting-outputs`.
[SEVERE] Failed after 1.8s
";
        let fail_out = filter_build_runner_with_exit(fail_raw, 1);
        assert!(
            fail_out.contains("[SEVERE] Conflicting outputs were detected"),
            "severe error must be preserved:\n{fail_out}"
        );
        assert!(
            fail_out.contains("--delete-conflicting-outputs"),
            "actionable flag hint must be preserved:\n{fail_out}"
        );
        assert!(
            fail_out.contains("[SEVERE] Failed after 1.8s"),
            "failure summary must be preserved:\n{fail_out}"
        );
        assert!(
            !fail_out.contains("[INFO]"),
            "info chatter must be stripped:\n{fail_out}"
        );
    }

    #[test]
    fn test_filter_build_runner_empty_and_unrecognized() {
        assert_eq!(filter_build_runner_with_exit("", 0), "");
        assert_eq!(filter_build_runner_with_exit("  \n", 0), "");
        let unknown = "Custom runner output";
        assert_eq!(filter_build_runner_with_exit(unknown, 0), unknown);
    }
}
