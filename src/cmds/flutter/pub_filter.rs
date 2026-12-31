//! Filter for `flutter pub` / `dart pub` (`get`, `upgrade`, `add`, `remove`)
//! output — strips dependency resolution chatter and redundant `(X.Y.Z available)`
//! lines while preserving mutations (`+`, `>`, `<`, `-`, `!`), security/discontinued
//! warnings, and version-solving failures.

use crate::core::arg_tokenizer::{self, Dialect, Flag, Grammar, ValueSpec};
use crate::core::guard;
use crate::core::runner::{self, RunOptions};
use crate::core::tee;
use crate::core::tracking;
use crate::core::truncate::{CAP_LIST, CAP_WARNINGS};
use crate::core::utils::{ChildArgExt, resolved_command, strip_ansi};
use anyhow::Result;
use regex::Regex;
use std::ffi::OsString;
use std::sync::LazyLock;

const MAX_MUTATIONS: usize = CAP_LIST;
const MAX_WARNINGS: usize = CAP_WARNINGS;

// --- CLI Grammar (`flutter pub get/upgrade/add/remove --help`) ---

const HELP: Flag = Flag::pair("h", "help");
const VERBOSE: Flag = Flag::pair("v", "verbose");
const DIRECTORY: Flag = Flag::pair("C", "directory").takes(ValueSpec::value());
const SDK: Flag = Flag::long("sdk").takes(ValueSpec::value());
const PATH: Flag = Flag::long("path").takes(ValueSpec::value());
const GIT_URL: Flag = Flag::long("git-url").takes(ValueSpec::value());
const GIT_REF: Flag = Flag::long("git-ref").takes(ValueSpec::value());
const GIT_PATH: Flag = Flag::long("git-path").takes(ValueSpec::value());
const HOSTED_URL: Flag = Flag::long("hosted-url").takes(ValueSpec::value());
const DEV: Flag = Flag::pair("d", "dev");
const OFFLINE: Flag = Flag::long("offline");
const NO_OFFLINE: Flag = Flag::long("no-offline");
const DRY_RUN: Flag = Flag::pair("n", "dry-run");
const ENFORCE_LOCKFILE: Flag = Flag::long("enforce-lockfile");
const NO_ENFORCE_LOCKFILE: Flag = Flag::long("no-enforce-lockfile");
const PRECOMPILE: Flag = Flag::long("precompile");
const NO_PRECOMPILE: Flag = Flag::long("no-precompile");
const EXAMPLE: Flag = Flag::long("example");
const NO_EXAMPLE: Flag = Flag::long("no-example");
const MAJOR_VERSIONS: Flag = Flag::long("major-versions");
const TIGHTEN: Flag = Flag::long("tighten");
const NO_TIGHTEN: Flag = Flag::long("no-tighten");

const PUB_GRAMMAR: Grammar = Grammar::new(
    Dialect::Posix,
    &[&[
        HELP,
        VERBOSE,
        DIRECTORY,
        SDK,
        PATH,
        GIT_URL,
        GIT_REF,
        GIT_PATH,
        HOSTED_URL,
        DEV,
        OFFLINE,
        NO_OFFLINE,
        DRY_RUN,
        ENFORCE_LOCKFILE,
        NO_ENFORCE_LOCKFILE,
        PRECOMPILE,
        NO_PRECOMPILE,
        EXAMPLE,
        NO_EXAMPLE,
        MAJOR_VERSIONS,
        TIGHTEN,
        NO_TIGHTEN,
    ]],
);

fn should_passthrough(subcmd_args: &[String]) -> bool {
    let tokens = arg_tokenizer::tokenize_grammar(subcmd_args, &PUB_GRAMMAR);
    tokens
        .iter()
        .any(|t| matches!(t.flag(), Some(&HELP | &VERBOSE)))
}

pub fn run_pub(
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
        "dart-pub"
    } else {
        "flutter-pub-get"
    };
    runner::run_filtered_with_exit(
        cmd,
        tool,
        &args_display,
        filter_flutter_pub_get_with_exit,
        RunOptions::with_tee(tee_label),
    )
}

// --- Output Parsing ---

static AVAILABLE_ONLY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s{2}[a-zA-Z0-9_]+\s+\S+\s+\(\S+\s+available\)\s*$").unwrap());

static NEWER_INCOMPATIBLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d+)\s+packages?\s+have\s+newer\s+versions\s+incompatible").unwrap()
});

static SUMMARY_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(Got dependencies!|Would get dependencies!|Changed \d+ dependenc(?:y|ies)!|Would change \d+ dependenc(?:y|ies)!|No dependencies changed\.|No dependencies would change\.)$",
    )
    .unwrap()
});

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

fn is_progress_chatter(trimmed: &str) -> bool {
    trimmed.starts_with("Resolving dependencies...")
        || trimmed.starts_with("Downloading packages...")
        || trimmed.starts_with("Running \"flutter pub ")
        || trimmed.starts_with("Running \"dart pub ")
}

fn is_outdated_hint(trimmed: &str) -> bool {
    trimmed.starts_with("Try ") && trimmed.contains("pub outdated")
}

fn is_mutation_line(trimmed: &str) -> bool {
    trimmed.starts_with("+ ")
        || trimmed.starts_with("> ")
        || trimmed.starts_with("< ")
        || trimmed.starts_with("- ")
        || trimmed.starts_with("! ")
}

fn is_important_warning(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("discontinued")
        || lower.contains("advisory")
        || lower.contains("retracted")
        || trimmed.starts_with("Warning:")
        || trimmed.starts_with("WARNING:")
}

pub fn filter_flutter_pub_get_with_exit(raw: &str, exit_code: i32) -> String {
    let clean = strip_ansi(raw);
    if clean.trim().is_empty() {
        return String::new();
    }

    let lines: Vec<&str> = clean.split('\n').map(collapse_cr).collect();

    if exit_code != 0 {
        let kept: Vec<&str> = lines
            .into_iter()
            .filter(|line| !is_progress_chatter(line.trim()))
            .collect();
        let body = kept.join("\n").trim().to_string();
        if body.is_empty() {
            return clean.trim().to_string();
        }
        return guard::never_worse(raw, &body).to_string();
    }

    let mut summary_line: Option<String> = None;
    let mut reported_newer_incompatible: Option<usize> = None;
    let mut counted_available: usize = 0;
    let mut mutations: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut unrecognized: Vec<String> = Vec::new();

    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || is_progress_chatter(trimmed) || is_outdated_hint(trimmed) {
            continue;
        }

        if SUMMARY_LINE_RE.is_match(trimmed) {
            summary_line = Some(trimmed.to_string());
            continue;
        }

        if let Some(caps) = NEWER_INCOMPATIBLE_RE.captures(trimmed) {
            if let Ok(n) = caps[1].parse::<usize>() {
                reported_newer_incompatible = Some(n);
            }
            continue;
        }

        if is_important_warning(trimmed) {
            warnings.push(trimmed.to_string());
            continue;
        }

        if is_mutation_line(trimmed) {
            mutations.push(trimmed.to_string());
            continue;
        }

        if AVAILABLE_ONLY_RE.is_match(line) {
            counted_available += 1;
            continue;
        }

        unrecognized.push(trimmed.to_string());
    }

    let newer_count = reported_newer_incompatible.unwrap_or(counted_available);
    let recognized_anything =
        summary_line.is_some() || !mutations.is_empty() || !warnings.is_empty() || newer_count > 0;

    if !recognized_anything {
        return clean.trim().to_string();
    }

    let mut out: Vec<String> = Vec::new();

    if !mutations.is_empty() {
        let shown = mutations.len().min(MAX_MUTATIONS);
        for m in &mutations[..shown] {
            out.push(m.clone());
        }
        if mutations.len() > MAX_MUTATIONS {
            let omitted = mutations.len() - MAX_MUTATIONS;
            out.push(format!("... (+{} more changes)", omitted));
            let all_mutations = mutations.join("\n");
            if let Some(hint) =
                tee::force_tee_tail_hint(&all_mutations, "flutter-pub-get", MAX_MUTATIONS + 1)
            {
                out.push(hint);
            }
        }
    }

    if !warnings.is_empty() {
        let shown = warnings.len().min(MAX_WARNINGS);
        for w in &warnings[..shown] {
            out.push(w.clone());
        }
        if warnings.len() > MAX_WARNINGS {
            let omitted = warnings.len() - MAX_WARNINGS;
            out.push(format!("... (+{} more warnings)", omitted));
            if let Some(hint) = tee::force_tee_hint(raw, "flutter-pub-get") {
                out.push(hint);
            }
        }
    }

    for extra in unrecognized {
        // Keep brief unexpected notes (e.g. executable build notices) only when few.
        if extra.starts_with("Building package executables")
            || extra.starts_with("Precompiling executables")
        {
            continue;
        }
        out.push(extra);
    }

    let base_summary = summary_line.unwrap_or_else(|| "Got dependencies!".to_string());
    if newer_count > 0 {
        out.push(format!(
            "{} ({} newer incompatible)",
            base_summary, newer_count
        ));
    } else {
        out.push(base_summary);
    }

    let result = out.join("\n");
    guard::never_worse(raw, &result).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::arg_tokenizer::{TokenKind, assert_takes_value_table};
    use crate::core::tracking::estimate_tokens;

    const PUB_GET_RAW: &str =
        include_str!("../../../tests/fixtures/flutter/flutter_pub_get_raw.txt");

    fn to_strings(slice: &[&str]) -> Vec<String> {
        slice.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_pub_grammar_matches_its_table() {
        assert_takes_value_table(
            &PUB_GRAMMAR,
            &[
                (TokenKind::Short, &["C"], Some(ValueSpec::value())),
                (
                    TokenKind::Long,
                    &[
                        "directory",
                        "sdk",
                        "path",
                        "git-url",
                        "git-ref",
                        "git-path",
                        "hosted-url",
                    ],
                    Some(ValueSpec::value()),
                ),
                (TokenKind::Short, &["h", "v", "n", "d"], None),
                (
                    TokenKind::Long,
                    &[
                        "help",
                        "verbose",
                        "dev",
                        "offline",
                        "no-offline",
                        "dry-run",
                        "enforce-lockfile",
                        "no-enforce-lockfile",
                        "precompile",
                        "no-precompile",
                        "example",
                        "no-example",
                        "major-versions",
                        "tighten",
                        "no-tighten",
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
        assert!(!should_passthrough(&to_strings(&["--offline"])));
        assert!(!should_passthrough(&to_strings(&["--dry-run"])));
        assert!(!should_passthrough(&to_strings(&["-C", "packages/app"])));
    }

    #[test]
    fn test_filter_pub_get_fixture_and_savings() {
        let out = filter_flutter_pub_get_with_exit(PUB_GET_RAW, 0);
        assert_eq!(out, "Got dependencies! (43 newer incompatible)");

        let raw_tokens = estimate_tokens(PUB_GET_RAW);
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
    fn test_filter_pub_get_keeps_mutations_and_warnings() {
        let raw = "\
Resolving dependencies... (1.8s)
Downloading packages...
+ http 1.2.2
> riverpod 2.6.1 (was 2.5.1)
< meta 1.15.0 (was 1.16.0)
- old_pkg 0.9.0
! local_pkg 1.0.0 (overridden)
  analyzer 14.7.0 (14.8.0 available)
  camera 0.11.4 (0.12.2 available)
  deprecated_pkg 1.0.0 (discontinued)
  vuln_pkg 2.0.0 (affected by advisory: GHSA-1234)
Got dependencies!
2 packages have newer versions incompatible with dependency constraints.
Try `flutter pub outdated` for more information.
";
        let out = filter_flutter_pub_get_with_exit(raw, 0);
        assert!(out.contains("+ http 1.2.2"), "missing added pkg:\n{out}");
        assert!(
            out.contains("> riverpod 2.6.1 (was 2.5.1)"),
            "missing upgraded pkg:\n{out}"
        );
        assert!(
            out.contains("< meta 1.15.0 (was 1.16.0)"),
            "missing downgraded pkg:\n{out}"
        );
        assert!(
            out.contains("- old_pkg 0.9.0"),
            "missing removed pkg:\n{out}"
        );
        assert!(
            out.contains("! local_pkg 1.0.0 (overridden)"),
            "missing overridden pkg:\n{out}"
        );
        assert!(
            out.contains("deprecated_pkg 1.0.0 (discontinued)"),
            "missing discontinued warning:\n{out}"
        );
        assert!(
            out.contains("vuln_pkg 2.0.0 (affected by advisory: GHSA-1234)"),
            "missing advisory warning:\n{out}"
        );
        assert!(
            !out.contains("analyzer 14.7.0"),
            "available-only line should be hidden:\n{out}"
        );
        assert!(
            out.contains("Got dependencies! (2 newer incompatible)"),
            "missing summary:\n{out}"
        );
    }

    #[test]
    fn test_filter_pub_get_preserves_version_solving_failure() {
        let raw = "\
Resolving dependencies... (1.2s)
Downloading packages...
Because mobile depends on flutter_riverpod >=3.0.0 which depends on riverpod 3.0.0, riverpod 3.0.0 is required.
So, because mobile depends on riverpod 2.6.1, version solving failed.
";
        let out = filter_flutter_pub_get_with_exit(raw, 1);
        assert!(
            !out.contains("Resolving dependencies"),
            "chatter should be stripped on failure:\n{out}"
        );
        assert!(
            out.contains("Because mobile depends on flutter_riverpod >=3.0.0"),
            "conflict explanation must be preserved:\n{out}"
        );
        assert!(
            out.contains("version solving failed."),
            "failure verdict must be preserved:\n{out}"
        );
    }

    #[test]
    fn test_filter_pub_get_caps_large_mutation_list() {
        let mut raw = String::from("Resolving dependencies... (1.0s)\n");
        for i in 1..=28 {
            raw.push_str(&format!("+ pkg_{i:02} 1.0.{i}\n"));
        }
        raw.push_str("Changed 28 dependencies!\n");

        let out = filter_flutter_pub_get_with_exit(&raw, 0);
        assert!(out.contains("+ pkg_01 1.0.1"), "missing first pkg:\n{out}");
        assert!(out.contains("+ pkg_20 1.0.20"), "missing 20th pkg:\n{out}");
        assert!(
            !out.contains("+ pkg_21 1.0.21"),
            "21st pkg should be capped:\n{out}"
        );
        assert!(
            out.contains("... (+8 more changes)"),
            "missing truncation note:\n{out}"
        );
        assert!(
            out.contains("Changed 28 dependencies!"),
            "missing summary:\n{out}"
        );
    }

    #[test]
    fn test_filter_pub_get_dry_run_no_changes() {
        let raw = "\
Resolving dependencies... (1.5s)
Downloading packages...
  analyzer 14.7.0 (14.8.0 available)
  http 1.6.0 (1.7.0 available)
No dependencies would change.
2 packages have newer versions incompatible with dependency constraints.
Try `flutter pub outdated` for more information.
";
        let out = filter_flutter_pub_get_with_exit(raw, 0);
        assert_eq!(out, "No dependencies would change. (2 newer incompatible)");
    }

    #[test]
    fn test_filter_pub_get_empty_and_unrecognized() {
        assert_eq!(filter_flutter_pub_get_with_exit("", 0), "");
        assert_eq!(filter_flutter_pub_get_with_exit("   \n", 0), "");
        let unknown = "Unexpected pub message";
        assert_eq!(filter_flutter_pub_get_with_exit(unknown, 0), unknown);
    }
}
