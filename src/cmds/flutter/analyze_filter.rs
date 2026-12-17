//! Filter for `flutter analyze` output — reassembles hard-wrapped multi-line
//! diagnostics, handles both Unix (`•`) and Windows (`-`) separators, strips
//! `. Try ...` boilerplate, and groups issues by file, severity, and rule.

use crate::core::arg_tokenizer::{self, Dialect, Flag, Grammar, ValueSpec};
use crate::core::guard;
use crate::core::runner::{self, RunOptions};
use crate::core::tee;
use crate::core::tracking;
use crate::core::truncate::{CAP_ERRORS, CAP_LIST, CAP_WARNINGS};
use crate::core::utils::{ChildArgExt, resolved_command, strip_ansi};
use anyhow::Result;
use regex::Regex;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::LazyLock;

const MAX_FILES: usize = CAP_LIST;
const MAX_ERROR_GROUPS: usize = CAP_ERRORS;
const MAX_NON_ERROR_GROUPS: usize = CAP_WARNINGS;
const MAX_TOP_RULES: usize = 5;
const MAX_LINES_SHOWN: usize = 5;

// --- CLI Grammar (`flutter analyze --help`) ---

const HELP: Flag = Flag::pair("h", "help");
const VERBOSE: Flag = Flag::pair("v", "verbose");
const WATCH: Flag = Flag::long("watch");
const WRITE: Flag = Flag::long("write").takes(ValueSpec::value());

const CURRENT_PACKAGE: Flag = Flag::long("current-package");
const NO_CURRENT_PACKAGE: Flag = Flag::long("no-current-package");
const SUGGESTIONS: Flag = Flag::long("suggestions");
const NO_SUGGESTIONS: Flag = Flag::long("no-suggestions");
const PUB: Flag = Flag::long("pub");
const NO_PUB: Flag = Flag::long("no-pub");
const CONGRATULATE: Flag = Flag::long("congratulate");
const NO_CONGRATULATE: Flag = Flag::long("no-congratulate");
const PREAMBLE: Flag = Flag::long("preamble");
const NO_PREAMBLE: Flag = Flag::long("no-preamble");
const FATAL_INFOS: Flag = Flag::long("fatal-infos");
const NO_FATAL_INFOS: Flag = Flag::long("no-fatal-infos");
const FATAL_WARNINGS: Flag = Flag::long("fatal-warnings");
const NO_FATAL_WARNINGS: Flag = Flag::long("no-fatal-warnings");

const ANALYZE_GRAMMAR: Grammar = Grammar::new(
    Dialect::Posix,
    &[&[
        HELP,
        VERBOSE,
        WATCH,
        WRITE,
        CURRENT_PACKAGE,
        NO_CURRENT_PACKAGE,
        SUGGESTIONS,
        NO_SUGGESTIONS,
        PUB,
        NO_PUB,
        CONGRATULATE,
        NO_CONGRATULATE,
        PREAMBLE,
        NO_PREAMBLE,
        FATAL_INFOS,
        NO_FATAL_INFOS,
        FATAL_WARNINGS,
        NO_FATAL_WARNINGS,
    ]],
);

fn should_passthrough(subcmd_args: &[String]) -> bool {
    let tokens = arg_tokenizer::tokenize_grammar(subcmd_args, &ANALYZE_GRAMMAR);
    tokens
        .iter()
        .any(|t| matches!(t.flag(), Some(&HELP | &VERBOSE | &WATCH | &WRITE)))
}

pub fn run_analyze(raw_args: &[OsString], subcmd_args: &[String], verbose: u8) -> Result<i32> {
    run_analyze_for("flutter", raw_args, subcmd_args, verbose)
}

pub fn run_analyze_for(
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
        "dart-analyze-issues"
    } else {
        "flutter-analyze-issues"
    };
    let tool_owned = tool.to_string();
    runner::run_filtered_with_exit(
        cmd,
        tool,
        &args_display,
        move |raw, exit_code| filter_analyze_with_exit(raw, exit_code, &tool_owned, tee_label),
        RunOptions::with_tee(tee_label),
    )
}

// --- Output Parsing ---

static DIAG_START_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*(error|warning|info)\s+(•|-)\s+(.+)$").unwrap());

static SUMMARY_ISSUES_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d+\s+issues?\s+found\.(?:\s+\(ran\s+in\s+([^)]+)\))?$").unwrap()
});

static SUMMARY_CLEAN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^No\s+issues\s+found!(?:\s+\(ran\s+in\s+([^)]+)\))?$").unwrap());

static LOCATION_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.+):(\d+):(\d+)$").unwrap());

static RULE_CODE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_]+$").unwrap());

static PUB_NEWER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d+\s+packages?\s+have\s+newer\s+versions\s+incompatible").unwrap()
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Severity {
    Error,
    Warning,
    Info,
}

impl Severity {
    fn from_str(s: &str) -> Option<Self> {
        match s {
            "error" => Some(Self::Error),
            "warning" => Some(Self::Warning),
            "info" => Some(Self::Info),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Info => "info",
        }
    }
}

#[derive(Debug, Clone)]
struct RawDiagnostic {
    severity: Severity,
    sep: &'static str,
    body: String,
    raw_line: String,
}

#[derive(Debug, Clone)]
struct Diagnostic {
    severity: Severity,
    file: String,
    line: usize,
    rule: String,
    message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct GroupKey {
    severity: Severity,
    rule: String,
    message: String,
}

struct IssueGroup {
    severity: Severity,
    rule: String,
    message: String,
    lines: Vec<usize>,
}

struct FileReport {
    file: String,
    error_count: usize,
    warning_count: usize,
    info_count: usize,
    groups: Vec<IssueGroup>,
}

fn is_preamble_line(trimmed: &str) -> bool {
    trimmed.starts_with("Analyzing ")
        || trimmed == "Resolving dependencies..."
        || trimmed == "Downloading packages..."
        || trimmed == "Got dependencies!"
        || trimmed.starts_with("Try `flutter pub outdated`")
        || trimmed.starts_with("Try flutter pub outdated")
        || PUB_NEWER_RE.is_match(trimmed)
}

fn shorten_message(msg: &str) -> String {
    let trimmed = msg.trim();
    if let Some(idx) = trimmed.find(". Try ") {
        trimmed[..idx].trim_end().to_string()
    } else {
        trimmed.to_string()
    }
}

fn parse_diagnostic(raw: &RawDiagnostic) -> Option<Diagnostic> {
    let sep_spaced = format!(" {} ", raw.sep);
    let (before_rule, rule_raw) = raw.body.rsplit_once(&sep_spaced)?;
    let rule = rule_raw.trim();
    if !RULE_CODE_RE.is_match(rule) {
        return None;
    }

    // `flutter analyze` puts location after message (`<msg> - <file:line:col> - <rule>`),
    // while `dart analyze` puts location before message (`<file:line:col> - <msg> - <rule>`).
    let (message_raw, loc_caps) = if let Some((msg, loc)) = before_rule.rsplit_once(&sep_spaced)
        && let Some(caps) = LOCATION_RE.captures(loc.trim())
    {
        (msg, caps)
    } else if let Some((loc, msg)) = before_rule.split_once(&sep_spaced)
        && let Some(caps) = LOCATION_RE.captures(loc.trim())
    {
        (msg, caps)
    } else {
        return None;
    };
    let file = loc_caps[1].trim().replace('\\', "/");
    let line: usize = loc_caps[2].parse().ok()?;
    let message = shorten_message(message_raw);

    Some(Diagnostic {
        severity: raw.severity,
        file,
        line,
        rule: rule.to_string(),
        message,
    })
}

fn format_severity_counts(errors: usize, warnings: usize, infos: usize) -> String {
    let mut parts = Vec::new();
    if errors > 0 {
        parts.push(format!(
            "{} {}",
            errors,
            if errors == 1 { "error" } else { "errors" }
        ));
    }
    if warnings > 0 {
        parts.push(format!(
            "{} {}",
            warnings,
            if warnings == 1 { "warning" } else { "warnings" }
        ));
    }
    if infos > 0 {
        parts.push(format!(
            "{} {}",
            infos,
            if infos == 1 { "info" } else { "infos" }
        ));
    }
    parts.join(", ")
}

fn format_line_list(lines: &[usize]) -> String {
    let shown: Vec<String> = lines
        .iter()
        .take(MAX_LINES_SHOWN)
        .map(|l| format!("L{l}"))
        .collect();
    if lines.len() > MAX_LINES_SHOWN {
        format!("[{}, +{}]", shown.join(", "), lines.len() - MAX_LINES_SHOWN)
    } else {
        format!("[{}]", shown.join(", "))
    }
}

fn format_group_line(group: &IssueGroup) -> String {
    let count_suffix = if group.lines.len() > 1 {
        format!(" (×{})", group.lines.len())
    } else {
        String::new()
    };
    format!(
        "  {} {}{}: {} {}",
        group.severity.as_str(),
        group.rule,
        count_suffix,
        group.message,
        format_line_list(&group.lines)
    )
}

fn render_full_report(
    header: &str,
    top_rules_line: Option<&str>,
    file_reports: &[FileReport],
    unparsed: &[String],
) -> String {
    let mut out = Vec::new();
    out.push(header.to_string());
    if let Some(tr) = top_rules_line {
        out.push(tr.to_string());
    }

    for report in file_reports {
        out.push(String::new());
        out.push(format!(
            "{} ({}):",
            report.file,
            format_severity_counts(report.error_count, report.warning_count, report.info_count)
        ));
        for group in &report.groups {
            out.push(format_group_line(group));
        }
    }

    if !unparsed.is_empty() {
        out.push(String::new());
        for line in unparsed {
            out.push(line.clone());
        }
    }

    out.join("\n")
}

/// Filter `flutter analyze` output by reassembling wrapped diagnostics and grouping
/// by file, severity, and rule code.
#[cfg(test)]
pub fn filter_flutter_analyze(raw: &str) -> String {
    filter_analyze_with_exit(raw, 0, "flutter", "flutter-analyze-issues")
}

#[cfg(test)]
pub fn filter_flutter_analyze_with_exit(raw: &str, exit_code: i32) -> String {
    filter_analyze_with_exit(raw, exit_code, "flutter", "flutter-analyze-issues")
}

pub fn filter_analyze_with_exit(raw: &str, exit_code: i32, tool: &str, tee_label: &str) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }

    let cleaned = strip_ansi(raw).replace("\r\n", "\n");
    let mut raw_diags: Vec<RawDiagnostic> = Vec::new();
    let mut unparsed_lines: Vec<String> = Vec::new();
    let mut is_clean = false;
    let mut ran_in: Option<String> = None;

    for raw_line in cleaned.lines() {
        // Collapse terminal spinner carriage-return updates on a single line.
        let effective_line = if raw_line.contains('\r') {
            raw_line
                .split('\r')
                .rev()
                .find(|seg| !seg.trim().is_empty())
                .unwrap_or("")
        } else {
            raw_line
        };

        let trimmed = effective_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(caps) = SUMMARY_CLEAN_RE.captures(trimmed) {
            is_clean = true;
            if let Some(m) = caps.get(1) {
                ran_in = Some(m.as_str().to_string());
            }
            continue;
        }

        if let Some(caps) = SUMMARY_ISSUES_RE.captures(trimmed) {
            if let Some(m) = caps.get(1) {
                ran_in = Some(m.as_str().to_string());
            }
            continue;
        }

        if is_preamble_line(trimmed) {
            continue;
        }

        if let Some(caps) = DIAG_START_RE.captures(effective_line) {
            let Some(severity) = Severity::from_str(&caps[1]) else {
                continue;
            };
            let sep = if &caps[2] == "•" { "•" } else { "-" };
            raw_diags.push(RawDiagnostic {
                severity,
                sep,
                body: caps[3].trim().to_string(),
                raw_line: trimmed.to_string(),
            });
            continue;
        }

        // Flutter wraps long diagnostic lines with 9 leading spaces (we accept >= 5).
        if effective_line.starts_with("     ")
            && let Some(last) = raw_diags.last_mut()
        {
            last.body.push(' ');
            last.body.push_str(trimmed);
            last.raw_line.push(' ');
            last.raw_line.push_str(trimmed);
            continue;
        }

        unparsed_lines.push(trimmed.to_string());
    }

    if raw_diags.is_empty() {
        if is_clean && unparsed_lines.is_empty() {
            let clean_msg = format!("{tool} analyze: No issues found");
            return guard::never_worse(raw, &clean_msg).to_string();
        }
        // Unrecognized output (e.g. missing pubspec.yaml, SDK crash): pass through safely.
        return raw.trim().to_string();
    }

    let mut diagnostics = Vec::with_capacity(raw_diags.len());
    for raw_diag in &raw_diags {
        match parse_diagnostic(raw_diag) {
            Some(diag) => diagnostics.push(diag),
            None => unparsed_lines.push(raw_diag.raw_line.clone()),
        }
    }

    if diagnostics.is_empty() {
        return raw.trim().to_string();
    }

    let mut total_errors = 0usize;
    let mut total_warnings = 0usize;
    let mut total_infos = 0usize;
    let mut rule_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_file: BTreeMap<String, BTreeMap<GroupKey, Vec<usize>>> = BTreeMap::new();

    for diag in diagnostics {
        match diag.severity {
            Severity::Error => total_errors += 1,
            Severity::Warning => total_warnings += 1,
            Severity::Info => total_infos += 1,
        }
        *rule_counts.entry(diag.rule.clone()).or_insert(0) += 1;
        let key = GroupKey {
            severity: diag.severity,
            rule: diag.rule,
            message: diag.message,
        };
        by_file
            .entry(diag.file)
            .or_default()
            .entry(key)
            .or_default()
            .push(diag.line);
    }

    let mut file_reports: Vec<FileReport> = by_file
        .into_iter()
        .map(|(file, groups_map)| {
            let mut error_count = 0usize;
            let mut warning_count = 0usize;
            let mut info_count = 0usize;
            let mut groups: Vec<IssueGroup> = groups_map
                .into_iter()
                .map(|(key, lines)| {
                    match key.severity {
                        Severity::Error => error_count += lines.len(),
                        Severity::Warning => warning_count += lines.len(),
                        Severity::Info => info_count += lines.len(),
                    }
                    IssueGroup {
                        severity: key.severity,
                        rule: key.rule,
                        message: key.message,
                        lines,
                    }
                })
                .collect();

            groups.sort_by(|a, b| {
                a.severity
                    .cmp(&b.severity)
                    .then_with(|| b.lines.len().cmp(&a.lines.len()))
                    .then_with(|| a.lines.first().cmp(&b.lines.first()))
                    .then_with(|| a.rule.cmp(&b.rule))
            });

            FileReport {
                file,
                error_count,
                warning_count,
                info_count,
                groups,
            }
        })
        .collect();

    file_reports.sort_by(|a, b| {
        let a_has_err = a.error_count > 0;
        let b_has_err = b.error_count > 0;
        let a_total = a.error_count + a.warning_count + a.info_count;
        let b_total = b.error_count + b.warning_count + b.info_count;
        b_has_err
            .cmp(&a_has_err)
            .then_with(|| b.error_count.cmp(&a.error_count))
            .then_with(|| b_total.cmp(&a_total))
            .then_with(|| a.file.cmp(&b.file))
    });

    let file_count = file_reports.len();
    let timing = ran_in.map(|t| format!(" ({t})")).unwrap_or_default();
    let header = format!(
        "{tool} analyze: {} in {} {}{}",
        format_severity_counts(total_errors, total_warnings, total_infos),
        file_count,
        if file_count == 1 { "file" } else { "files" },
        timing
    );

    let mut top_rules: Vec<(String, usize)> = rule_counts.into_iter().collect();
    top_rules.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let top_rules_line = if top_rules.is_empty() {
        None
    } else {
        let items: Vec<String> = top_rules
            .into_iter()
            .take(MAX_TOP_RULES)
            .map(|(rule, count)| format!("{rule} ({count})"))
            .collect();
        Some(format!("top rules: {}", items.join(", ")))
    };

    let mut out = Vec::new();
    out.push(header.clone());
    if let Some(ref tr) = top_rules_line {
        out.push(tr.clone());
    }

    let mut shown_files = 0usize;
    let mut shown_error_groups = 0usize;
    let mut shown_non_error_groups = 0usize;
    let mut omitted_files = 0usize;
    let mut omitted_groups = 0usize;

    for report in &file_reports {
        if shown_files >= MAX_FILES {
            omitted_files += 1;
            continue;
        }

        let mut file_lines = Vec::new();
        let mut file_omitted_groups = 0usize;
        for group in &report.groups {
            let can_show = match group.severity {
                Severity::Error => {
                    if shown_error_groups < MAX_ERROR_GROUPS {
                        shown_error_groups += 1;
                        true
                    } else {
                        false
                    }
                }
                Severity::Warning | Severity::Info => {
                    if shown_non_error_groups < MAX_NON_ERROR_GROUPS {
                        shown_non_error_groups += 1;
                        true
                    } else {
                        false
                    }
                }
            };

            if can_show {
                file_lines.push(format_group_line(group));
            } else {
                file_omitted_groups += 1;
            }
        }

        if file_lines.is_empty() {
            omitted_files += 1;
            omitted_groups += file_omitted_groups;
            continue;
        }

        shown_files += 1;
        out.push(String::new());
        out.push(format!(
            "{} ({}):",
            report.file,
            format_severity_counts(report.error_count, report.warning_count, report.info_count)
        ));
        out.extend(file_lines);
        if file_omitted_groups > 0 {
            omitted_groups += file_omitted_groups;
            out.push(format!("  ... +{file_omitted_groups} more issue groups"));
        }
    }

    if !unparsed_lines.is_empty() {
        out.push(String::new());
        for line in unparsed_lines.iter().take(CAP_WARNINGS) {
            out.push(line.clone());
        }
        if unparsed_lines.len() > CAP_WARNINGS {
            out.push(format!(
                "... +{} more lines",
                unparsed_lines.len() - CAP_WARNINGS
            ));
        }
    }

    let truncated = omitted_files > 0 || omitted_groups > 0 || unparsed_lines.len() > CAP_WARNINGS;
    if omitted_files > 0 {
        out.push(format!(
            "... +{omitted_files} more {}",
            if omitted_files == 1 { "file" } else { "files" }
        ));
    }
    // When exit_code != 0, `RunOptions::with_tee("flutter-analyze-issues")` already
    // emits the recovery hint once; only emit an internal hint on exit_code == 0
    // (e.g., non-fatal warnings/infos truncated without a failing exit code).
    if truncated && exit_code == 0 {
        let full = render_full_report(
            &header,
            top_rules_line.as_deref(),
            &file_reports,
            &unparsed_lines,
        );
        if let Some(hint) = tee::force_tee_hint(&full, tee_label) {
            out.push(hint);
        }
    }

    let filtered = out.join("\n");
    guard::never_worse(raw, &filtered).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::arg_tokenizer::{TokenKind, assert_takes_value_table};
    use crate::core::tracking::estimate_tokens;

    #[test]
    fn test_analyze_grammar_matches_its_table() {
        assert_takes_value_table(
            &ANALYZE_GRAMMAR,
            &[
                (TokenKind::Long, &["write"], Some(ValueSpec::value())),
                (
                    TokenKind::Long,
                    &[
                        "help",
                        "verbose",
                        "watch",
                        "current-package",
                        "no-current-package",
                        "suggestions",
                        "no-suggestions",
                        "pub",
                        "no-pub",
                        "congratulate",
                        "no-congratulate",
                        "preamble",
                        "no-preamble",
                        "fatal-infos",
                        "no-fatal-infos",
                        "fatal-warnings",
                        "no-fatal-warnings",
                    ],
                    None,
                ),
                (TokenKind::Short, &["h", "v"], None),
            ],
        );
    }

    #[test]
    fn test_should_passthrough_flags() {
        for args in [
            &["-h"][..],
            &["--help"],
            &["-v"],
            &["--verbose"],
            &["--watch"],
            &["--write", "report.txt"],
            &["--write=report.txt"],
        ] {
            let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            assert!(
                should_passthrough(&owned),
                "expected passthrough for {:?}",
                args
            );
        }

        for args in [
            &[][..],
            &["--no-pub"],
            &["--fatal-infos", "--fatal-warnings"],
            &["lib/main.dart"],
        ] {
            let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            assert!(
                !should_passthrough(&owned),
                "expected filtered run for {:?}",
                args
            );
        }
    }

    #[test]
    fn test_filter_flutter_analyze_windows_fixture_and_savings() {
        let raw = include_str!("../../../tests/fixtures/flutter/flutter_analyze_raw.txt");
        let filtered = filter_flutter_analyze(raw);

        assert!(
            filtered.starts_with("flutter analyze: 227 errors in 13 files (4.7s)"),
            "unexpected header:\n{}",
            filtered
        );
        assert!(
            filtered.contains(
                "top rules: undefined_class (73), undefined_method (69), undefined_identifier (45), invalid_constant (40)"
            ),
            "missing top rules:\n{}",
            filtered
        );
        assert!(
            filtered.contains("lib/core/theme/app_colors.dart (140 errors):"),
            "missing top file group:\n{}",
            filtered
        );
        assert!(
            filtered.contains("error undefined_class (×40): Undefined class 'Color' [L30, L31, L32, L33, L34, +35]"),
            "missing deduplicated group with line cap:\n{}",
            filtered
        );
        assert!(
            !filtered.contains("Try changing the name"),
            "boilerplate '. Try ...' suggestion should be trimmed:\n{}",
            filtered
        );

        let raw_tokens = estimate_tokens(raw);
        let filtered_tokens = estimate_tokens(&filtered);
        let savings = 100.0 * (1.0 - (filtered_tokens as f64 / raw_tokens as f64));
        assert!(
            savings >= 90.0,
            "expected >= 90% token savings on flutter_analyze_raw.txt, got {:.1}% ({} -> {})",
            savings,
            raw_tokens,
            filtered_tokens
        );
    }

    #[test]
    fn test_filter_flutter_analyze_clean_output() {
        let raw = include_str!("../../../tests/fixtures/flutter/flutter_analyze_clean_raw.txt");
        let filtered = filter_flutter_analyze(raw);
        assert_eq!(filtered, "flutter analyze: No issues found");

        let raw_tokens = estimate_tokens(raw);
        let filtered_tokens = estimate_tokens(&filtered);
        let savings = 100.0 * (1.0 - (filtered_tokens as f64 / raw_tokens as f64));
        assert!(
            savings >= 20.0,
            "expected >= 20% token savings on clean fixture, got {:.1}% ({} -> {})",
            savings,
            raw_tokens,
            filtered_tokens
        );
    }

    #[test]
    fn test_filter_flutter_analyze_unix_bullet_mixed_severities() {
        let raw = "\
Analyzing my_app...

   info • Prefer const with constant constructors • lib/main.dart:12:14 • prefer_const_constructors
   info • Prefer const with constant constructors • lib/main.dart:18:10 • prefer_const_constructors
warning • The value of the local variable 'x' isn't used. Try removing the variable or using it • lib/utils.dart:42:9 • unused_local_variable
  error • Target of URI doesn't exist: 'package:foo/bar.dart'. Try creating the file referenced by the URI • lib/api.dart:1:8 • uri_does_not_exist

4 issues found. (ran in 1.5s)
";
        let filtered = filter_flutter_analyze(raw);

        assert!(
            filtered.starts_with("flutter analyze: 1 error, 1 warning, 2 infos in 3 files (1.5s)")
        );
        // File with error must appear before warning/info files.
        let api_pos = filtered.find("lib/api.dart").expect("missing lib/api.dart");
        let main_pos = filtered
            .find("lib/main.dart")
            .expect("missing lib/main.dart");
        let utils_pos = filtered
            .find("lib/utils.dart")
            .expect("missing lib/utils.dart");
        assert!(api_pos < main_pos && api_pos < utils_pos);
        assert!(filtered.contains(
            "error uri_does_not_exist: Target of URI doesn't exist: 'package:foo/bar.dart' [L1]"
        ));
        assert!(filtered.contains("info prefer_const_constructors (×2): Prefer const with constant constructors [L12, L18]"));
        assert!(filtered.contains(
            "warning unused_local_variable: The value of the local variable 'x' isn't used [L42]"
        ));
    }

    #[test]
    fn test_filter_flutter_analyze_truncation_cap() {
        let mut raw = String::from("Analyzing big_app...\n\n");
        for i in 1..=25 {
            raw.push_str(&format!(
                "  error - Undefined name 'sym_{i}'. Try correcting the name - lib/file_{i:02}.dart:{i}:1 - undefined_identifier\n"
            ));
        }
        raw.push_str("\n25 issues found. (ran in 3.1s)\n");

        let filtered = filter_flutter_analyze(&raw);
        assert!(filtered.starts_with("flutter analyze: 25 errors in 25 files (3.1s)"));
        assert!(
            filtered.contains("... +5 more files"),
            "expected file cap truncation notice:\n{}",
            filtered
        );
        assert!(
            filtered.contains("lib/file_20.dart"),
            "expected 20th file to be shown:\n{}",
            filtered
        );
        assert!(
            !filtered.contains("lib/file_21.dart"),
            "expected 21st file to be truncated:\n{}",
            filtered
        );

        let filtered_fail = filter_flutter_analyze_with_exit(&raw, 1);
        assert!(
            filtered_fail.contains("... +5 more files"),
            "expected file cap truncation notice on exit 1:\n{}",
            filtered_fail
        );
        assert!(
            !filtered_fail.contains("[full output:"),
            "exit_code != 0 should leave recovery hint to RunOptions::with_tee:\n{}",
            filtered_fail
        );
    }

    #[test]
    fn test_filter_dart_analyze_location_first_format() {
        let raw = "\
Analyzing app_colors.dart...

  error - app_colors.dart:30:9 - Undefined class 'Color'. Try changing the name to the name of an existing class. - undefined_class
  error - app_colors.dart:31:9 - Undefined class 'Color'. Try changing the name to the name of an existing class. - undefined_class
  warning - app_colors.dart:45:7 - The value of the local variable 'x' isn't used. Try removing the variable. - unused_local_variable

3 issues found.
";
        let out = filter_analyze_with_exit(raw, 3, "dart", "dart-analyze-issues");
        assert!(
            out.starts_with("dart analyze: 2 errors, 1 warning in 1 file"),
            "unexpected header:\n{out}"
        );
        assert!(
            out.contains("error undefined_class (×2): Undefined class 'Color' [L30, L31]"),
            "missing grouped dart analyze error:\n{out}"
        );
        assert!(
            out.contains("warning unused_local_variable: The value of the local variable 'x' isn't used [L45]"),
            "missing dart analyze warning:\n{out}"
        );
    }

    #[test]
    fn test_filter_flutter_analyze_empty_and_unrecognized() {
        assert_eq!(filter_flutter_analyze(""), "");
        assert_eq!(filter_flutter_analyze("   \n\t "), "");

        let err = "Error: No pubspec.yaml file found.\nThis command should be run from the root of your Flutter project.";
        assert_eq!(filter_flutter_analyze(err), err);
    }
}
