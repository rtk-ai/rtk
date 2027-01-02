//! Deduplicates repeated log lines and shows counts instead.

use crate::core::guard::never_worse;
use crate::core::tracking;
use crate::core::truncate::{CAP_WARNINGS, reduced};
use crate::core::utils::truncate;
use anyhow::Result;
use regex::Regex;
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead};
use std::path::Path;
use std::sync::LazyLock;

static TIMESTAMP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d{4}[-/]\d{2}[-/]\d{2}[T ]\d{2}:\d{2}:\d{2}[.,]?\d*\s*").unwrap()
});
static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")
        .unwrap()
});
static HEX_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"0x[0-9a-fA-F]+").unwrap());
static NUM_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b\d{4,}\b").unwrap());
static PATH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/[\w./\-]+").unwrap());

/// Filter and deduplicate log output
pub fn run_file(file: &Path, verbose: u8) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    if verbose > 0 {
        eprintln!("Analyzing log: {}", file.display());
    }

    let content = fs::read_to_string(file)?;
    let result = analyze_logs(&content);
    let shown = never_worse(&content, &result);
    println!("{}", shown);
    timer.track(&super::read::cat_label(file), "rtk log", &content, shown);
    Ok(())
}

/// Filter logs from stdin
pub fn run_stdin(_verbose: u8) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    let mut content = String::new();
    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        content.push_str(&line?);
        content.push('\n');
    }

    let result = analyze_logs(&content);
    let shown = never_worse(&content, &result);
    println!("{}", shown);

    timer.track("log (stdin)", "rtk log (stdin)", &content, shown);

    Ok(())
}

/// For use by other modules
pub fn run_stdin_str(content: &str) -> String {
    analyze_logs(content)
}

fn analyze_logs(content: &str) -> String {
    let mut result = Vec::new();
    let mut error_counts: HashMap<String, usize> = HashMap::new();
    let mut warn_counts: HashMap<String, usize> = HashMap::new();
    let mut info_counts: HashMap<String, usize> = HashMap::new();
    let mut unique_errors: Vec<String> = Vec::new();
    let mut unique_warnings: Vec<String> = Vec::new();
    let mut unclassified_count = 0;
    let mut examples = Vec::new();
    // Leave room for error and warning details when the log is mostly routine output.
    const MAX_OTHER_EXAMPLES: usize = reduced(CAP_WARNINGS, 7);

    // Use module-level LazyLock regexes for normalization

    for line in content.lines() {
        let line_lower = line.to_lowercase();

        // Normalize for deduplication
        let normalized =
            normalize_log_line(line, &TIMESTAMP_RE, &UUID_RE, &HEX_RE, &NUM_RE, &PATH_RE);

        // Categorize. The error bucket also covers severity labels above ERROR
        // (CRITICAL, FATAL, ALERT, EMERGENCY, SEVERE, PANIC) — these are the most
        // important lines in a log and were previously dropped as noise when they
        // didn't literally contain "error".
        if is_go_test_failure(line)
            || line_lower.contains("error")
            || line_lower.contains("fatal")
            || line_lower.contains("panic")
            || line_lower.contains("critical")
            || line_lower.contains("alert")
            || line_lower.contains("emerg")
            || line_lower.contains("severe")
        {
            let count = error_counts.entry(normalized.clone()).or_insert(0);
            if *count == 0 {
                unique_errors.push(line.to_string());
            }
            *count += 1;
        } else if line_lower.contains("warn") || line_lower.contains("notice") {
            let count = warn_counts.entry(normalized.clone()).or_insert(0);
            if *count == 0 {
                unique_warnings.push(line.to_string());
            }
            *count += 1;
        } else if line_lower.contains("info") {
            *info_counts.entry(normalized).or_insert(0) += 1;
        } else if !line.trim().is_empty() {
            unclassified_count += 1;
            if examples.len() < MAX_OTHER_EXAMPLES && !examples.contains(&line) {
                examples.push(line);
            }
        }
    }

    // Summary
    let total_errors: usize = error_counts.values().sum();
    let total_warnings: usize = warn_counts.values().sum();
    let total_info: usize = info_counts.values().sum();

    result.push("Log Summary".to_string());
    result.push(format!(
        "   [error] {} errors ({} unique)",
        total_errors,
        error_counts.len()
    ));
    result.push(format!(
        "   [warn] {} warnings ({} unique)",
        total_warnings,
        warn_counts.len()
    ));
    result.push(format!("   [info] {} info messages", total_info));
    let mut example_range = 0..0;
    if unclassified_count > 0 {
        let unit = if unclassified_count == 1 {
            "line"
        } else {
            "lines"
        };
        result.push(format!(
            "   [other] {unclassified_count} unclassified {unit}"
        ));
        example_range = result.len()..result.len() + examples.len();
        for line in examples {
            result.push(format!("      {}", truncate(line, 100)));
        }
    }
    result.push(String::new());

    // Errors with counts
    if !unique_errors.is_empty() {
        result.push("[ERRORS]".to_string());

        // Sort by count
        let mut error_list: Vec<_> = error_counts.iter().collect();
        error_list.sort_by(|a, b| b.1.cmp(a.1));

        const MAX_LOG_ERRORS: usize = CAP_WARNINGS;
        for (normalized, count) in error_list.iter().take(MAX_LOG_ERRORS) {
            // Find original message
            let original = unique_errors
                .iter()
                .find(|e| {
                    &normalize_log_line(e, &TIMESTAMP_RE, &UUID_RE, &HEX_RE, &NUM_RE, &PATH_RE)
                        == *normalized
                })
                .map(|s| s.as_str())
                .unwrap_or(normalized);

            let truncated = if original.len() > 100 {
                let t: String = original.chars().take(97).collect();
                format!("{}...", t)
            } else {
                original.to_string()
            };

            if **count > 1 {
                result.push(format!("   [×{}] {}", count, truncated));
            } else {
                result.push(format!("   {}", truncated));
            }
        }

        if error_list.len() > MAX_LOG_ERRORS {
            result.push(format!(
                "   ... +{} more unique errors",
                error_list.len() - MAX_LOG_ERRORS
            ));
        }
        result.push(String::new());
    }

    // Warnings with counts
    if !unique_warnings.is_empty() {
        result.push("[WARNINGS]".to_string());

        let mut warn_list: Vec<_> = warn_counts.iter().collect();
        warn_list.sort_by(|a, b| b.1.cmp(a.1));

        // warnings are lower severity than errors — show fewer.
        const MAX_LOG_WARNS: usize = reduced(CAP_WARNINGS, 5);
        for (normalized, count) in warn_list.iter().take(MAX_LOG_WARNS) {
            let original = unique_warnings
                .iter()
                .find(|w| {
                    &normalize_log_line(w, &TIMESTAMP_RE, &UUID_RE, &HEX_RE, &NUM_RE, &PATH_RE)
                        == *normalized
                })
                .map(|s| s.as_str())
                .unwrap_or(normalized);

            let truncated = if original.len() > 100 {
                let t: String = original.chars().take(97).collect();
                format!("{}...", t)
            } else {
                original.to_string()
            };

            if **count > 1 {
                result.push(format!("   [×{}] {}", count, truncated));
            } else {
                result.push(format!("   {}", truncated));
            }
        }

        if warn_list.len() > MAX_LOG_WARNS {
            result.push(format!(
                "   ... +{} more unique warnings",
                warn_list.len() - MAX_LOG_WARNS
            ));
        }
    }

    // Prefer the failed test names over samples if the full summary would fall back to raw.
    let summary = result.join("\n");
    if !example_range.is_empty()
        && tracking::estimate_tokens(&summary) > tracking::estimate_tokens(content)
        && unique_errors.iter().any(|line| is_go_test_failure(line))
    {
        result.drain(example_range);
        return result.join("\n");
    }
    summary
}

fn is_go_test_failure(line: &str) -> bool {
    line.trim_start().starts_with("--- FAIL: ")
}

fn normalize_log_line(
    line: &str,
    timestamp_re: &Regex,
    uuid_re: &Regex,
    hex_re: &Regex,
    num_re: &Regex,
    path_re: &Regex,
) -> String {
    // Go subtests use slashes in their names, so path normalization would merge siblings.
    if is_go_test_failure(line) {
        return line.trim().to_string();
    }
    let mut normalized = timestamp_re.replace_all(line, "").to_string();
    normalized = uuid_re.replace_all(&normalized, "<UUID>").to_string();
    normalized = hex_re.replace_all(&normalized, "<HEX>").to_string();
    normalized = num_re.replace_all(&normalized, "<NUM>").to_string();
    normalized = path_re.replace_all(&normalized, "<PATH>").to_string();
    normalized.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unclassified_lines_are_counted_with_distinct_bounded_examples() {
        let mut log = String::new();
        for id in 1..=40 {
            log.push_str(&format!("api-log-line\nrequest served id={id}\n"));
        }
        let result = run_stdin_str(&log);
        assert!(
            result.ends_with(concat!(
                "   [other] 80 unclassified lines\n",
                "      api-log-line\n",
                "      request served id=1\n",
                "      request served id=2\n",
            )),
            "{result}"
        );
        assert!(result.len() < log.len());
    }

    #[test]
    fn unclassified_examples_are_truncated_only_past_100_characters() {
        let at_limit = "é".repeat(100);
        let over_limit = "界".repeat(101);
        let result = run_stdin_str(&format!("{at_limit}\n{over_limit}\n"));
        let expected = format!("      {at_limit}\n      {}...\n", "界".repeat(97));
        assert!(result.ends_with(&expected), "{result}");
    }

    #[test]
    fn unclassified_lines_in_mixed_logs_exclude_blank_lines() {
        let result = run_stdin_str("INFO ready\nWARN retry\nERROR timeout\n\n  \nworker stopped\n");
        assert!(result.contains("1 info messages"));
        assert!(result.contains("1 warnings"));
        assert!(result.contains("1 errors"));
        assert!(
            result.contains("   [other] 1 unclassified line\n      worker stopped\n"),
            "{result}"
        );
        assert!(!run_stdin_str(" \nINFO ready\n").contains("unclassified"));
    }

    #[test]
    fn go_test_failures_survive_the_log_summary() {
        let log = concat!(
            "--- FAIL: TestAdd (0.00s)\n",
            "    math_test.go:5: want 5, got 4\n",
            "--- FAIL: TestHalf (0.00s)\n",
            "    math_test.go:6: want 2, got 3\n",
            "--- FAIL: TestDouble (0.00s)\n",
            "    math_test.go:7: want 8, got 6\n",
            "--- FAIL: TestSquare (0.00s)\n",
            "    math_test.go:8: want 9, got 6\n",
            "FAIL\nexit status 1\nFAIL\texample.com/repro\t0.002s\n",
        );
        let summary = run_stdin_str(log);
        let shown = never_worse(log, &summary);
        assert!(shown.contains("[error] 4 errors (4 unique)"), "{shown}");
        for name in ["TestAdd", "TestHalf", "TestDouble", "TestSquare"] {
            assert!(shown.contains(name), "{shown}");
        }
    }

    #[test]
    fn go_test_failures_keep_distinct_subtest_names() {
        let result = run_stdin_str(concat!(
            "    --- FAIL: TestMath/add (0.00s)\r\n",
            "    --- FAIL: TestMath/half (0.00s)\r\n",
            "quoted --- FAIL: TestOther\r\n",
            "FAIL\r\n",
        ));
        assert!(result.contains("[error] 2 errors (2 unique)"), "{result}");
        assert!(result.contains("TestMath/add"), "{result}");
        assert!(result.contains("TestMath/half"), "{result}");
    }

    #[test]
    fn test_analyze_logs() {
        let logs = r#"
2024-01-01 10:00:00 ERROR: Connection failed to /api/server
2024-01-01 10:00:01 ERROR: Connection failed to /api/server
2024-01-01 10:00:02 ERROR: Connection failed to /api/server
2024-01-01 10:00:03 WARN: Retrying connection
2024-01-01 10:00:04 INFO: Connected
"#;
        let result = analyze_logs(logs);
        assert!(result.contains("×3"));
        assert!(result.contains("ERRORS"));
    }

    #[test]
    fn test_analyze_logs_extended_severity_keywords() {
        let logs = "2024-01-01 10:00:00 CRITICAL: disk full\n\
                    2024-01-01 10:00:01 ALERT: memory pressure\n\
                    2024-01-01 10:00:02 emerg: system shutdown imminent\n\
                    2024-01-01 10:00:03 SEVERE: data corruption detected\n\
                    2024-01-01 10:00:04 notice: config reloaded\n";
        let result = analyze_logs(logs);
        assert!(
            result.contains("ERRORS"),
            "critical/alert/emerg/severe should count as errors"
        );
        assert!(
            result.contains("WARNINGS"),
            "notice should count as warning"
        );
    }

    #[test]
    fn test_analyze_logs_multibyte() {
        let logs = format!(
            "2024-01-01 10:00:00 ERROR: {} connection failed\n\
             2024-01-01 10:00:01 WARN: {} retry attempt\n",
            "ข้อผิดพลาด".repeat(15),
            "คำเตือน".repeat(15)
        );
        let result = analyze_logs(&logs);
        // Should not panic even with very long multi-byte messages
        assert!(result.contains("ERRORS"));
    }
}
