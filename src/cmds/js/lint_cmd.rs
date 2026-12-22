//! Filters ESLint and Biome linter output, grouping violations by rule.

use crate::cmds::python::sqlfluff_cmd;
use crate::core::config;
use crate::core::shell::{display_args, quote_program, with_args};
use crate::core::stream::exec_capture;
use crate::core::tracking;
use crate::core::truncate::{CAP_ERRORS, CAP_WARNINGS};
use crate::core::utils::{
    MissingTool, from_json_str, resolved_command, strip_ansi, tool_exec, truncate,
};
use crate::mypy_cmd;
use crate::ruff_cmd;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Deserialize, Serialize)]
struct EslintMessage {
    #[serde(rename = "ruleId")]
    rule_id: Option<String>,
    severity: u8,
    message: String,
    line: usize,
    column: usize,
}

#[derive(Debug, Deserialize, Serialize)]
struct EslintResult {
    #[serde(rename = "filePath")]
    file_path: String,
    messages: Vec<EslintMessage>,
    #[serde(rename = "errorCount")]
    error_count: usize,
    #[serde(rename = "warningCount")]
    warning_count: usize,
}

#[derive(Debug, Deserialize)]
struct PylintDiagnostic {
    #[serde(rename = "type")]
    msg_type: String, // "warning", "error", "convention", "refactor"
    #[allow(dead_code)]
    module: String,
    #[allow(dead_code)]
    obj: String,
    #[allow(dead_code)]
    line: usize,
    #[allow(dead_code)]
    column: usize,
    path: String,
    symbol: String, // rule code like "unused-variable"
    #[allow(dead_code)]
    message: String,
    #[serde(rename = "message-id")]
    message_id: String, // e.g., "W0612"
}

/// Check if a linter is Python-based (uses pip/pipx, not npm/pnpm)
fn is_python_linter(linter: &str) -> bool {
    matches!(linter, "ruff" | "pylint" | "mypy" | "flake8" | "sqlfluff")
}

/// Strip package manager prefixes (npx, bunx, pnpm, pnpm exec, yarn) from args.
/// Returns the number of args to skip.
fn strip_pm_prefix(args: &[String]) -> usize {
    let pm_names = ["npx", "bunx", "pnpm", "yarn"];
    let mut skip = 0;
    for arg in args {
        if pm_names.contains(&arg.as_str()) || arg == "exec" {
            skip += 1;
        } else {
            break;
        }
    }
    skip
}

/// The package runner named at the front of the args, if any. `bunx eslint`
/// and `pnpm exec eslint` both name one; a bare `exec` does not.
fn named_runner(args: &[String], skip: usize) -> Option<&str> {
    args[..skip]
        .iter()
        .map(String::as_str)
        .find(|a| *a != "exec")
}

/// Detect the linter name from args (after stripping PM prefixes).
/// Returns the linter name and whether it was explicitly specified.
fn detect_linter(args: &[String]) -> (&str, bool) {
    let is_path_or_flag = args.is_empty()
        || args[0].starts_with('-')
        || args[0].contains('/')
        || args[0].contains('.');

    if is_path_or_flag {
        ("eslint", false)
    } else {
        (&args[0], true)
    }
}

/// `runner` is the package runner the user named (`bunx eslint`), or None when
/// nothing was named and lockfile detection applies.
pub fn run(runner: Option<&str>, args: &[String], verbose: u8) -> Result<i32> {
    let timer = tracking::TimedExecution::start();

    let skip = strip_pm_prefix(args);
    let effective_args = &args[skip..];
    // A runner stripped from the args was still named by the user, so it wins
    // over lockfile detection just as an explicitly threaded one does.
    let runner = runner.or_else(|| named_runner(args, skip));

    let (linter, explicit) = detect_linter(effective_args);

    // sqlfluff owns its own argv and its own rendering: routing, format-flag
    // detection and failure handling live in `sqlfluff_cmd::plan` so this entry
    // point and `rtk sqlfluff ...` cannot drift apart.
    let sqlfluff =
        (linter == "sqlfluff").then(|| sqlfluff_cmd::plan_for_lint(&effective_args[1..]));

    // Python linter use resolved_command() directly (they're on PATH via pip/pipx)
    // JS linters use package_manager_exec (npx/pnpm exec)
    let mut cmd = if is_python_linter(linter) {
        resolved_command(linter)
    } else {
        tool_exec(runner, linter, MissingTool::Fail)
    };

    // Add format flags based on linter
    match linter {
        "eslint" => {
            cmd.arg("-f").arg("json");
        }
        // Force JSON output for ruff check
        "ruff" if !effective_args.contains(&"--output-format".to_string()) => {
            cmd.arg("check").arg("--output-format=json");
        }
        // Force JSON2 output for pylint
        "pylint" if !effective_args.contains(&"--output-format".to_string()) => {
            cmd.arg("--output-format=json2");
        }
        // sqlfluff's full argv comes from the plan below, flags included.
        "sqlfluff" => {}
        "mypy" => {
            // mypy uses default text output (no special flags)
        }
        _ => {
            // Other linters: no special formatting
        }
    }

    // Add user arguments (skip first if it was the linter name, and skip "check" for ruff if we added it)
    let start_idx = if !explicit {
        0
    } else if linter == "ruff" && !effective_args.is_empty() && effective_args[0] == "ruff" {
        // Skip "ruff" and "check" if we already added "check"
        if effective_args.len() > 1 && effective_args[1] == "check" {
            2
        } else {
            1
        }
    } else {
        1
    };

    if let Some(plan) = &sqlfluff {
        // sqlfluff's argv is planned whole, subcommand and format flags included.
        cmd.args(&plan.args);
    } else {
        for arg in &effective_args[start_idx..] {
            // Skip --output-format if we already added it
            if linter == "ruff" && arg.starts_with("--output-format") {
                continue;
            }
            if linter == "pylint" && arg.starts_with("--output-format") {
                continue;
            }
            cmd.arg(arg);
        }
    }

    // Default to current directory if no path specified (for ruff/pylint/mypy/eslint)
    if matches!(linter, "ruff" | "pylint" | "mypy" | "eslint") {
        let has_path = effective_args
            .iter()
            .skip(start_idx)
            .any(|a| !a.starts_with('-') && !a.contains('='));
        if !has_path {
            cmd.arg(".");
        }
    }

    if verbose > 0 {
        eprintln!("Running: {} with structured output", linter);
    }

    let result = exec_capture(&mut cmd).context(format!(
        "Failed to run {}. Is it installed? Try: pip install {} (or npm/pnpm for JS linters)",
        linter, linter
    ))?;

    // Check if process was killed by signal (SIGABRT, SIGKILL, etc.)
    if !result.success() && result.exit_code > 128 {
        eprintln!("[warn] Linter process terminated abnormally (possibly out of memory)");
        if !result.stderr.is_empty() {
            eprintln!(
                "stderr: {}",
                result.stderr.lines().take(5).collect::<Vec<_>>().join("\n")
            );
        }
        return Ok(result.exit_code);
    }

    let raw = combine_streams(&result.stdout, &result.stderr);

    // Dispatch to appropriate filter based on linter
    let filtered = if let Some(plan) = &sqlfluff {
        plan.render(&result.stdout, result.exit_code)
    } else {
        match linter {
            "eslint" => filter_eslint_output(&result.stdout, &result.stderr, result.exit_code),
            "ruff" => {
                // Reuse ruff_cmd's JSON parser
                if !result.stdout.trim().is_empty() {
                    ruff_cmd::filter_ruff_check_json(&result.stdout)
                } else {
                    "Ruff: No issues found".to_string()
                }
            }
            "pylint" => filter_pylint_json(&result.stdout),
            "mypy" => mypy_cmd::filter_mypy_output(&raw),
            _ => filter_generic_lint(&raw),
        }
    };

    let hint = crate::core::tee::tee_and_hint(&raw, "lint", result.exit_code);
    let shown = crate::core::runner::emit_guarded(&filtered, hint.as_deref(), &raw);

    let tracked = with_args(
        &quote_program(linter),
        &display_args(&effective_args[start_idx..]),
    );
    timer.track(&tracked, &format!("rtk lint {tracked}"), &raw, &shown);

    if !result.success() {
        return Ok(result.exit_code);
    }

    Ok(0)
}

/// Combine stdout and stderr without adding stray blank lines when one stream is empty.
fn combine_streams(stdout: &str, stderr: &str) -> String {
    match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout.to_string(),
        (true, false) => stderr.to_string(),
        (false, false) if stdout.ends_with('\n') => format!("{stdout}{stderr}"),
        (false, false) => format!("{stdout}\n{stderr}"),
    }
}

/// Filter ESLint output - group by rule and file, or surface stderr cleanly on failure.
fn filter_eslint_output(stdout: &str, stderr: &str, exit_code: i32) -> String {
    let results: Result<Vec<EslintResult>, _> = from_json_str(stdout);

    let results = match results {
        Ok(r) => r,
        Err(e) => return format_eslint_unparsed(stdout, stderr, exit_code, &e),
    };

    // Count total issues
    let total_errors: usize = results.iter().map(|r| r.error_count).sum();
    let total_warnings: usize = results.iter().map(|r| r.warning_count).sum();
    let total_files = results.iter().filter(|r| !r.messages.is_empty()).count();

    if total_errors == 0 && total_warnings == 0 {
        if exit_code != 0 {
            let clean_stderr = strip_ansi(stderr);
            let stderr_trimmed = clean_stderr.trim();
            if !stderr_trimmed.is_empty() {
                return truncate(stderr_trimmed, config::limits().passthrough_max_chars);
            }
        }
        return "ESLint: No issues found".to_string();
    }

    // Group messages by rule
    let mut by_rule: HashMap<String, usize> = HashMap::new();
    for result in &results {
        for msg in &result.messages {
            if let Some(rule) = &msg.rule_id {
                *by_rule.entry(rule.clone()).or_insert(0) += 1;
            }
        }
    }

    // Group by file
    let mut by_file: Vec<(&EslintResult, usize)> = results
        .iter()
        .filter(|r| !r.messages.is_empty())
        .map(|r| (r, r.messages.len()))
        .collect();
    by_file.sort_by_key(|b| std::cmp::Reverse(b.1));

    // Build output
    let mut result = String::new();
    result.push_str(&format!(
        "ESLint: {} errors, {} warnings in {} files\n",
        total_errors, total_warnings, total_files
    ));

    // Show top rules
    let mut rule_counts: Vec<_> = by_rule.iter().collect();
    rule_counts.sort_by(|a, b| b.1.cmp(a.1));

    if !rule_counts.is_empty() {
        result.push_str("Top rules:\n");
        for (rule, count) in rule_counts.iter().take(10) {
            result.push_str(&format!("  {} ({}x)\n", rule, count));
        }
        result.push('\n');
    }

    // Show top files with most issues, plus the top rules in each
    const MAX_FILES: usize = CAP_WARNINGS;
    result.push_str("Top files:\n");
    for (file_result, count) in by_file.iter().take(MAX_FILES) {
        let short_path = compact_path(&file_result.file_path);
        result.push_str(&format!("  {} ({} issues)\n", short_path, count));

        let mut file_rules: HashMap<String, usize> = HashMap::new();
        for msg in &file_result.messages {
            if let Some(rule) = &msg.rule_id {
                *file_rules.entry(rule.clone()).or_insert(0) += 1;
            }
        }
        let mut file_rule_counts: Vec<_> = file_rules.iter().collect();
        file_rule_counts.sort_by(|a, b| b.1.cmp(a.1));
        for (rule, count) in file_rule_counts.iter().take(3) {
            result.push_str(&format!("    {} ({})\n", rule, count));
        }
    }

    if by_file.len() > MAX_FILES {
        result.push_str(&format!("\n… +{} more files\n", by_file.len() - MAX_FILES));
        let all_file_lines = by_file
            .iter()
            .map(|(r, count)| format!("{} ({} issues)", compact_path(&r.file_path), count))
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(hint) =
            crate::core::tee::force_tee_tail_hint(&all_file_lines, "eslint-files", MAX_FILES + 1)
        {
            result.push_str(&format!("  {}\n", hint));
        }
    }

    result.trim().to_string()
}

/// Format ESLint output when stdout is not valid JSON.
///
/// ESLint crashes (e.g., exit 2 on invalid config or missing tsconfig project)
/// write diagnostics to stderr with empty or non-JSON stdout; surface stderr
/// directly rather than hiding it behind a JSON parse error.
fn format_eslint_unparsed(
    stdout: &str,
    stderr: &str,
    exit_code: i32,
    parse_err: &serde_json::Error,
) -> String {
    let clean_stdout = strip_ansi(stdout);
    let clean_stderr = strip_ansi(stderr);
    let stdout_trimmed = clean_stdout.trim();
    let stderr_trimmed = clean_stderr.trim();
    let max_chars = config::limits().passthrough_max_chars;

    match (stderr_trimmed.is_empty(), stdout_trimmed.is_empty()) {
        (false, true) => truncate(stderr_trimmed, max_chars),
        (false, false) if exit_code != 0 => {
            // Put stderr first so noisy stdout cannot push the crash error past the cap.
            truncate(&format!("{stderr_trimmed}\n{stdout_trimmed}"), max_chars)
        }
        (false, false) => truncate(&format!("{stdout_trimmed}\n{stderr_trimmed}"), max_chars),
        (true, true) => String::new(),
        (true, false) if exit_code != 0 => truncate(stdout_trimmed, max_chars),
        (true, false) => format!(
            "ESLint output (JSON parse failed: {})\n{}",
            parse_err,
            truncate(stdout_trimmed, max_chars)
        ),
    }
}

/// Filter pylint JSON2 output - group by symbol and file
fn filter_pylint_json(output: &str) -> String {
    let diagnostics: Result<Vec<PylintDiagnostic>, _> = serde_json::from_str(output);

    let diagnostics = match diagnostics {
        Ok(d) => d,
        Err(e) => {
            // Fallback if JSON parsing fails
            return format!(
                "Pylint output (JSON parse failed: {})\n{}",
                e,
                truncate(output, config::limits().passthrough_max_chars)
            );
        }
    };

    if diagnostics.is_empty() {
        return "Pylint: No issues found".to_string();
    }

    // Count by type
    let mut errors = 0;
    let mut warnings = 0;
    let mut conventions = 0;
    let mut refactors = 0;

    for diag in &diagnostics {
        match diag.msg_type.as_str() {
            "error" => errors += 1,
            "warning" => warnings += 1,
            "convention" => conventions += 1,
            "refactor" => refactors += 1,
            _ => {}
        }
    }

    // Count unique files
    let unique_files: std::collections::HashSet<_> = diagnostics.iter().map(|d| &d.path).collect();
    let total_files = unique_files.len();

    // Group by symbol (rule code)
    let mut by_symbol: HashMap<String, usize> = HashMap::new();
    for diag in &diagnostics {
        let key = format!("{} ({})", diag.symbol, diag.message_id);
        *by_symbol.entry(key).or_insert(0) += 1;
    }

    // Group by file
    let mut by_file: HashMap<&str, usize> = HashMap::new();
    for diag in &diagnostics {
        *by_file.entry(&diag.path).or_insert(0) += 1;
    }

    let mut file_counts: Vec<_> = by_file.iter().collect();
    file_counts.sort_by(|a, b| b.1.cmp(a.1));

    // Build output
    let mut result = String::new();
    result.push_str(&format!(
        "Pylint: {} issues in {} files\n",
        diagnostics.len(),
        total_files
    ));

    if errors > 0 || warnings > 0 {
        result.push_str(&format!("  {} errors, {} warnings", errors, warnings));
        if conventions > 0 || refactors > 0 {
            result.push_str(&format!(
                ", {} conventions, {} refactors",
                conventions, refactors
            ));
        }
        result.push('\n');
    }

    // Show top symbols (rules)
    let mut symbol_counts: Vec<_> = by_symbol.iter().collect();
    symbol_counts.sort_by(|a, b| b.1.cmp(a.1));

    if !symbol_counts.is_empty() {
        result.push_str("Top rules:\n");
        for (symbol, count) in symbol_counts.iter().take(10) {
            result.push_str(&format!("  {} ({}x)\n", symbol, count));
        }
        result.push('\n');
    }

    // Show top files
    const MAX_FILES: usize = CAP_WARNINGS;
    result.push_str("Top files:\n");
    for (file, count) in file_counts.iter().take(MAX_FILES) {
        let short_path = compact_path(file);
        result.push_str(&format!("  {} ({} issues)\n", short_path, count));

        // Show top 3 rules in this file
        let mut file_symbols: HashMap<String, usize> = HashMap::new();
        for diag in diagnostics.iter().filter(|d| &d.path == *file) {
            let key = format!("{} ({})", diag.symbol, diag.message_id);
            *file_symbols.entry(key).or_insert(0) += 1;
        }

        let mut file_symbol_counts: Vec<_> = file_symbols.iter().collect();
        file_symbol_counts.sort_by(|a, b| b.1.cmp(a.1));

        for (symbol, count) in file_symbol_counts.iter().take(3) {
            result.push_str(&format!("    {} ({})\n", symbol, count));
        }
    }

    if file_counts.len() > MAX_FILES {
        result.push_str(&format!(
            "\n… +{} more files\n",
            file_counts.len() - MAX_FILES
        ));
        let all_file_lines = file_counts
            .iter()
            .map(|(file, count)| format!("{} ({} issues)", compact_path(file), count))
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(hint) =
            crate::core::tee::force_tee_tail_hint(&all_file_lines, "pylint-files", MAX_FILES + 1)
        {
            result.push_str(&format!("  {}\n", hint));
        }
    }

    result.trim().to_string()
}

/// Filter generic linter output (fallback for non-ESLint linters)
fn filter_generic_lint(output: &str) -> String {
    let mut warnings = 0;
    let mut errors = 0;
    let mut issues: Vec<String> = Vec::new();

    for line in output.lines() {
        let line_lower = line.to_lowercase();
        if line_lower.contains("warning") {
            warnings += 1;
            issues.push(line.to_string());
        }
        if line_lower.contains("error") && !line_lower.contains("0 error") {
            errors += 1;
            issues.push(line.to_string());
        }
    }

    if errors == 0 && warnings == 0 {
        return "Lint: No issues found".to_string();
    }

    let mut result = String::new();
    result.push_str(&format!("Lint: {} errors, {} warnings\n", errors, warnings));

    const MAX_ISSUES: usize = CAP_ERRORS;
    for issue in issues.iter().take(MAX_ISSUES) {
        result.push_str(&format!("{}\n", truncate(issue, 100)));
    }

    if issues.len() > MAX_ISSUES {
        result.push_str(&format!("\n… +{} more issues\n", issues.len() - MAX_ISSUES));
        let all_issues = issues.join("\n");
        if let Some(hint) =
            crate::core::tee::force_tee_tail_hint(&all_issues, "lint-issues", MAX_ISSUES + 1)
        {
            result.push_str(&format!("  {}\n", hint));
        }
    }

    result.trim().to_string()
}

/// Compact file path (remove common prefixes)
fn compact_path(path: &str) -> String {
    // Remove common prefixes like /Users/..., /home/..., C:\
    let path = path.replace('\\', "/");

    if let Some(pos) = path.rfind("/src/") {
        format!("src/{}", &path[pos + 5..])
    } else if let Some(pos) = path.rfind("/lib/") {
        format!("lib/{}", &path[pos + 5..])
    } else if let Some(pos) = path.rfind('/') {
        path[pos + 1..].to_string()
    } else {
        path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_filter_eslint_json() {
        let json = r#"[
            {
                "filePath": "/Users/test/project/src/utils.ts",
                "messages": [
                    {
                        "ruleId": "prefer-const",
                        "severity": 1,
                        "message": "Use const instead of let",
                        "line": 10,
                        "column": 5
                    },
                    {
                        "ruleId": "prefer-const",
                        "severity": 1,
                        "message": "Use const instead of let",
                        "line": 15,
                        "column": 5
                    }
                ],
                "errorCount": 0,
                "warningCount": 2
            },
            {
                "filePath": "/Users/test/project/src/api.ts",
                "messages": [
                    {
                        "ruleId": "@typescript-eslint/no-unused-vars",
                        "severity": 2,
                        "message": "Variable x is unused",
                        "line": 20,
                        "column": 10
                    }
                ],
                "errorCount": 1,
                "warningCount": 0
            }
        ]"#;

        let result = filter_eslint_output(json, "", 1);
        assert!(result.contains("ESLint:"));
        assert!(result.contains("prefer-const"));
        assert!(result.contains("no-unused-vars"));
        assert!(result.contains("src/utils.ts"));
    }

    #[test]
    fn test_filter_eslint_clean_exit_0() {
        let result = filter_eslint_output("[]", "", 0);
        assert_eq!(result, "ESLint: No issues found");
    }

    #[test]
    fn test_filter_eslint_crash_exit_2_empty_stdout_surfaces_stderr() {
        let stderr = "Oops! Something went wrong! :(\n\nESLint: 9.39.4\n\nError: path/to/file.ts was not found by the project service. Consider either including it in the tsconfig.json or including it in allowDefaultProject.\n    at getFileName (node_modules/@typescript-eslint/typescript-estree/dist/useProgramFromProjectService.js:123:15)\n";
        let result = filter_eslint_output("", stderr, 2);

        assert!(
            !result.contains("JSON parse failed"),
            "crash should not be hidden behind JSON parse error: {result}"
        );
        assert!(result.contains("Oops! Something went wrong! :("));
        assert!(result.contains("ESLint: 9.39.4"));
        assert!(result.contains("was not found by the project service"));
    }

    #[test]
    fn test_filter_eslint_crash_exit_2_strips_ansi_and_bounds_large_stderr() {
        let max_chars = config::limits().passthrough_max_chars;
        let frame = "    at parseAndGenerateServices (node_modules/@typescript-eslint/parser/dist/parser.js:156:32)\n";
        let stderr = format!(
            "\x1b[31mOops! Something went wrong! :(\x1b[0m\n\nESLint: 9.39.4\n\nError: project service failure\n{}",
            frame.repeat(60)
        );
        let raw = combine_streams("", &stderr);
        let filtered = filter_eslint_output("", &stderr, 2);

        assert!(!filtered.contains("\x1b["));
        assert!(!filtered.contains("JSON parse failed"));
        assert!(filtered.contains("Oops! Something went wrong! :("));
        assert!(filtered.contains("Error: project service failure"));
        assert!(filtered.chars().count() <= max_chars);
        assert!(filtered.ends_with("..."));

        let hint = Some("[full output: rtk recall abcd1234]");
        let shown = crate::core::runner::emit_guarded(&filtered, hint, &raw);
        assert!(shown.contains("Oops! Something went wrong! :("));
        assert!(shown.contains("[full output: rtk recall abcd1234]"));
        assert!(shown.len() < raw.len());
    }

    #[test]
    fn test_filter_eslint_crash_exit_2_non_json_stdout_and_stderr() {
        let noisy_stdout = "plugin debug line\n".repeat(200);
        let stderr = "Oops! Something went wrong! :(\n\nESLint: 9.39.4\n\nError: Cannot find module 'missing-plugin'\n";
        let result = filter_eslint_output(&noisy_stdout, stderr, 2);

        assert!(!result.contains("JSON parse failed"));
        assert!(
            result.starts_with("Oops! Something went wrong! :("),
            "stderr should come first so noisy stdout cannot truncate the crash: {result}"
        );
        assert!(result.contains("Cannot find module 'missing-plugin'"));
        assert!(result.contains("plugin debug line"));
    }

    #[test]
    fn test_filter_eslint_non_json_stdout_empty_stderr() {
        let exit0 = filter_eslint_output("unexpected output", "", 0);
        assert!(exit0.contains("JSON parse failed"));
        assert!(exit0.contains("unexpected output"));

        let exit2 = filter_eslint_output("Invalid option '--bogus'", "", 2);
        assert!(!exit2.contains("JSON parse failed"));
        assert_eq!(exit2, "Invalid option '--bogus'");
    }

    #[test]
    fn test_filter_eslint_empty_stdout_and_stderr() {
        assert_eq!(filter_eslint_output("", "", 0), "");
        assert_eq!(filter_eslint_output("   \n", "  ", 2), "");
    }

    #[test]
    fn test_filter_eslint_exit_2_empty_json_with_stderr_avoids_false_green() {
        let stderr = "ESLint configuration error";
        let result = filter_eslint_output("[]", stderr, 2);
        assert_eq!(result, stderr);
    }

    #[test]
    fn test_filter_eslint_valid_json_ignores_stderr_warnings() {
        let json = r#"[{"filePath":"/project/src/app.ts","messages":[{"ruleId":"no-console","severity":2,"message":"Unexpected console statement.","line":1,"column":1}],"errorCount":1,"warningCount":0}]"#;
        let stderr =
            "(node:12345) ExperimentalWarning: Importing JSON modules is an experimental feature.";
        let result = filter_eslint_output(json, stderr, 1);

        assert!(result.contains("ESLint: 1 errors, 0 warnings in 1 files"));
        assert!(result.contains("no-console"));
        assert!(!result.contains("ExperimentalWarning"));
    }

    #[test]
    fn test_filter_eslint_exit_0_non_json_stdout_with_stderr() {
        let result = filter_eslint_output("v9.39.4\n", "(node:123) DeprecationWarning\n", 0);
        assert!(!result.contains("JSON parse failed"));
        assert!(result.starts_with("v9.39.4"));
        assert!(result.contains("DeprecationWarning"));
    }

    #[test]
    fn test_combine_streams_avoids_spurious_newlines() {
        assert_eq!(combine_streams("", ""), "");
        assert_eq!(combine_streams("out\n", ""), "out\n");
        assert_eq!(combine_streams("", "err\n"), "err\n");
        assert_eq!(combine_streams("out\n", "err\n"), "out\nerr\n");
        assert_eq!(combine_streams("out\r\n", "err\r\n"), "out\r\nerr\r\n");
        assert_eq!(combine_streams("out", "err"), "out\nerr");
    }

    #[test]
    fn test_compact_path() {
        assert_eq!(
            compact_path("/Users/foo/project/src/utils.ts"),
            "src/utils.ts"
        );
        assert_eq!(
            compact_path("C:\\Users\\project\\src\\api.ts"),
            "src/api.ts"
        );
        assert_eq!(compact_path("simple.ts"), "simple.ts");
    }

    #[test]
    fn test_filter_pylint_json_no_issues() {
        let output = "[]";
        let result = filter_pylint_json(output);
        assert!(result.contains("Pylint"));
        assert!(result.contains("No issues found"));
    }

    #[test]
    fn test_filter_pylint_json_with_issues() {
        let json = r#"[
            {
                "type": "warning",
                "module": "main",
                "obj": "",
                "line": 10,
                "column": 0,
                "path": "src/main.py",
                "symbol": "unused-variable",
                "message": "Unused variable 'x'",
                "message-id": "W0612"
            },
            {
                "type": "warning",
                "module": "main",
                "obj": "foo",
                "line": 15,
                "column": 4,
                "path": "src/main.py",
                "symbol": "unused-variable",
                "message": "Unused variable 'y'",
                "message-id": "W0612"
            },
            {
                "type": "error",
                "module": "utils",
                "obj": "bar",
                "line": 20,
                "column": 0,
                "path": "src/utils.py",
                "symbol": "undefined-variable",
                "message": "Undefined variable 'z'",
                "message-id": "E0602"
            }
        ]"#;

        let result = filter_pylint_json(json);
        assert!(result.contains("3 issues"));
        assert!(result.contains("2 files"));
        assert!(result.contains("1 errors, 2 warnings"));
        assert!(result.contains("unused-variable (W0612)"));
        assert!(result.contains("undefined-variable (E0602)"));
        assert!(result.contains("main.py"));
        assert!(result.contains("utils.py"));
    }

    #[test]
    fn test_strip_pm_prefix_npx() {
        let args: Vec<String> = vec!["npx".into(), "eslint".into(), "src/".into()];
        assert_eq!(strip_pm_prefix(&args), 1);
    }

    #[test]
    fn test_strip_pm_prefix_bunx() {
        let args: Vec<String> = vec!["bunx".into(), "eslint".into(), ".".into()];
        assert_eq!(strip_pm_prefix(&args), 1);
    }

    #[test]
    fn test_strip_pm_prefix_pnpm_exec() {
        let args: Vec<String> = vec!["pnpm".into(), "exec".into(), "eslint".into()];
        assert_eq!(strip_pm_prefix(&args), 2);
    }

    #[test]
    fn test_strip_pm_prefix_none() {
        let args: Vec<String> = vec!["eslint".into(), "src/".into()];
        assert_eq!(strip_pm_prefix(&args), 0);
    }

    #[test]
    fn test_strip_pm_prefix_empty() {
        let args: Vec<String> = vec![];
        assert_eq!(strip_pm_prefix(&args), 0);
    }

    #[test]
    fn test_detect_linter_eslint() {
        let args: Vec<String> = vec!["eslint".into(), "src/".into()];
        let (linter, explicit) = detect_linter(&args);
        assert_eq!(linter, "eslint");
        assert!(explicit);
    }

    #[test]
    fn test_detect_linter_default_on_path() {
        let args: Vec<String> = vec!["src/".into()];
        let (linter, explicit) = detect_linter(&args);
        assert_eq!(linter, "eslint");
        assert!(!explicit);
    }

    #[test]
    fn test_detect_linter_default_on_flag() {
        let args: Vec<String> = vec!["--max-warnings=0".into()];
        let (linter, explicit) = detect_linter(&args);
        assert_eq!(linter, "eslint");
        assert!(!explicit);
    }

    #[test]
    fn test_detect_linter_after_npx_strip() {
        // Simulates: rtk lint npx eslint src/ → after strip_pm_prefix, args = ["eslint", "src/"]
        let full_args: Vec<String> = vec!["npx".into(), "eslint".into(), "src/".into()];
        let skip = strip_pm_prefix(&full_args);
        let effective = &full_args[skip..];
        let (linter, _) = detect_linter(effective);
        assert_eq!(linter, "eslint");
    }

    #[test]
    fn test_detect_linter_after_pnpm_exec_strip() {
        let full_args: Vec<String> =
            vec!["pnpm".into(), "exec".into(), "biome".into(), "check".into()];
        let skip = strip_pm_prefix(&full_args);
        let effective = &full_args[skip..];
        let (linter, _) = detect_linter(effective);
        assert_eq!(linter, "biome");
    }

    #[test]
    fn test_is_python_linter() {
        assert!(is_python_linter("ruff"));
        assert!(is_python_linter("pylint"));
        assert!(is_python_linter("mypy"));
        assert!(is_python_linter("flake8"));
        assert!(is_python_linter("sqlfluff"));
        assert!(!is_python_linter("eslint"));
        assert!(!is_python_linter("biome"));
        assert!(!is_python_linter("unknown"));
    }

    #[test]
    fn test_named_runner_recovers_the_stripped_prefix() {
        let args: Vec<String> = ["bunx", "eslint", "."]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let skip = strip_pm_prefix(&args);
        assert_eq!(named_runner(&args, skip), Some("bunx"));

        let args: Vec<String> = ["pnpm", "exec", "eslint"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let skip = strip_pm_prefix(&args);
        assert_eq!(named_runner(&args, skip), Some("pnpm"));

        let args: Vec<String> = ["eslint", "src"].iter().map(|s| s.to_string()).collect();
        let skip = strip_pm_prefix(&args);
        assert_eq!(named_runner(&args, skip), None);
    }
}
