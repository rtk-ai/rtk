//! Filter for `flutter build <target>` output — strips font tree-shaking,
//! Gradle/Xcode/Web/Desktop progress noise, Java `-Xlint` notes, and KGP
//! migration boilerplate while preserving built artifact paths and build errors.

use crate::core::arg_tokenizer::{self, Dialect, Flag, Grammar, ValueSpec};
use crate::core::guard;
use crate::core::runner::{self, RunOptions};
use crate::core::tracking;
use crate::core::truncate::{CAP_ERRORS, CAP_WARNINGS};
use crate::core::utils::{ChildArgExt, resolved_command, strip_ansi};
use anyhow::Result;
use regex::Regex;
use std::ffi::OsString;
use std::sync::LazyLock;

const MAX_WARNINGS: usize = CAP_WARNINGS;
const MAX_ERROR_BLOCKS: usize = CAP_ERRORS;
const MAX_LINES_PER_ERROR_BLOCK: usize = 8;

// --- CLI Grammar (`flutter build <target> --help`) ---

const HELP: Flag = Flag::pair("h", "help");
const VERBOSE: Flag = Flag::pair("v", "verbose");

// Value flags
const FLAVOR: Flag = Flag::long("flavor").takes(ValueSpec::value());
const TARGET: Flag = Flag::pair("t", "target").takes(ValueSpec::value());
const DART_DEFINE: Flag = Flag::pair("D", "dart-define").takes(ValueSpec::value());
const DART_DEFINE_FROM_FILE: Flag = Flag::long("dart-define-from-file").takes(ValueSpec::value());
const BUILD_NAME: Flag = Flag::long("build-name").takes(ValueSpec::value());
const BUILD_NUMBER: Flag = Flag::long("build-number").takes(ValueSpec::value());
const SPLIT_DEBUG_INFO: Flag = Flag::long("split-debug-info").takes(ValueSpec::value());
const TARGET_PLATFORM: Flag = Flag::long("target-platform").takes(ValueSpec::value());
const EXPORT_OPTIONS_PLIST_PASCAL: Flag =
    Flag::long("ExportOptionsPlist").takes(ValueSpec::value());
const EXPORT_OPTIONS_PLIST: Flag = Flag::long("export-options-plist").takes(ValueSpec::value());
const EXPORT_METHOD: Flag = Flag::long("export-method").takes(ValueSpec::value());
const BASE_HREF: Flag = Flag::long("base-href").takes(ValueSpec::value());
const PWA_STRATEGY: Flag = Flag::long("pwa-strategy").takes(ValueSpec::value());
const WEB_RENDERER: Flag = Flag::long("web-renderer").takes(ValueSpec::value());
const OPTIMIZATION_LEVEL: Flag = Flag::long("optimization-level").takes(ValueSpec::value());
const ANDROID_PROJECT_ARG: Flag = Flag::long("android-project-arg").takes(ValueSpec::value());

// Common boolean flags
const RELEASE: Flag = Flag::long("release");
const DEBUG: Flag = Flag::long("debug");
const PROFILE: Flag = Flag::long("profile");
const TREE_SHAKE_ICONS: Flag = Flag::long("tree-shake-icons");
const NO_TREE_SHAKE_ICONS: Flag = Flag::long("no-tree-shake-icons");
const SPLIT_PER_ABI: Flag = Flag::long("split-per-abi");
const OBFUSCATE: Flag = Flag::long("obfuscate");
const PUB: Flag = Flag::long("pub");
const NO_PUB: Flag = Flag::long("no-pub");
const CODESIGN: Flag = Flag::long("codesign");
const NO_CODESIGN: Flag = Flag::long("no-codesign");
const WASM: Flag = Flag::long("wasm");
const SOURCE_MAPS: Flag = Flag::long("source-maps");
const NO_SOURCE_MAPS: Flag = Flag::long("no-source-maps");
const ANALYZE_SIZE: Flag = Flag::long("analyze-size");
const CONFIG_ONLY: Flag = Flag::long("config-only");

const BUILD_GRAMMAR: Grammar = Grammar::new(
    Dialect::Posix,
    &[&[
        HELP,
        VERBOSE,
        FLAVOR,
        TARGET,
        DART_DEFINE,
        DART_DEFINE_FROM_FILE,
        BUILD_NAME,
        BUILD_NUMBER,
        SPLIT_DEBUG_INFO,
        TARGET_PLATFORM,
        EXPORT_OPTIONS_PLIST_PASCAL,
        EXPORT_OPTIONS_PLIST,
        EXPORT_METHOD,
        BASE_HREF,
        PWA_STRATEGY,
        WEB_RENDERER,
        OPTIMIZATION_LEVEL,
        ANDROID_PROJECT_ARG,
        RELEASE,
        DEBUG,
        PROFILE,
        TREE_SHAKE_ICONS,
        NO_TREE_SHAKE_ICONS,
        SPLIT_PER_ABI,
        OBFUSCATE,
        PUB,
        NO_PUB,
        CODESIGN,
        NO_CODESIGN,
        WASM,
        SOURCE_MAPS,
        NO_SOURCE_MAPS,
        ANALYZE_SIZE,
        CONFIG_ONLY,
    ]],
);

fn should_passthrough(subcmd_args: &[String]) -> bool {
    let tokens = arg_tokenizer::tokenize_grammar(subcmd_args, &BUILD_GRAMMAR);
    tokens
        .iter()
        .any(|t| matches!(t.flag(), Some(&HELP | &VERBOSE)))
}

pub fn run_build(raw_args: &[OsString], subcmd_args: &[String], verbose: u8) -> Result<i32> {
    if should_passthrough(subcmd_args) {
        return runner::run_passthrough("flutter", raw_args, verbose);
    }

    let mut cmd = resolved_command("flutter");
    cmd.child_args(raw_args);
    let args_display = tracking::args_display(raw_args);
    runner::run_filtered_with_exit(
        cmd,
        "flutter",
        &args_display,
        filter_flutter_build_with_exit,
        RunOptions::with_tee("flutter-build"),
    )
}

// --- Output Parsing ---

static KGP_WARNING_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^WARNING:\s+Your app uses the following plugins that apply Kotlin Gradle Plugin \(KGP\):\s*(.+)$",
    )
    .unwrap()
});

static ARTIFACT_BUILT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[✓√]\s+Built\s+.+|Built\s+build[/\\].+)$").unwrap());

static FONT_TREE_SHAKE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^Font asset ".*" was tree-shaken"#).unwrap());

static PROGRESS_NOISE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:Running Gradle task\b|Running Xcode build\b|Xcode build done\b|Compiling\s+\S+|Building\s+.+\s+application\.\.\.|Building with sound null safety|Resolving dependencies\.\.\.|Downloading packages\.\.\.|Got dependencies!|Running pod install\.\.\.|Archiving\s+|Signing\s+)",
    )
    .unwrap()
});

static JAVA_NOTE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^Note:\s+(?:.+uses unchecked or unsafe operations\.|.+uses or overrides a deprecated API\.|Recompile with -Xlint:|Some input files use\b)",
    )
    .unwrap()
});

static ERROR_START_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:Error:|FAILURE:|Target\s+\S+\s+failed:|BUILD FAILED\b|\*\s+What went wrong:|\*\s+Where:|>\s+Execution failed for task\b|e:\s+|error:|ld:\s+|clang:\s+error:|.+:\d+:\d+:\s+Error:|Exception:|Unhandled exception:)",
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

fn is_kgp_boilerplate_line(trimmed: &str) -> bool {
    trimmed.is_empty()
        || trimmed.starts_with("Future versions of Flutter will fail")
        || trimmed.starts_with("Please check the changelogs")
        || trimmed.starts_with("If no such version exists")
        || trimmed.starts_with("an issue against a plugin:")
        || trimmed.starts_with("If you are a plugin author")
        || trimmed.contains("migrate-to-built-in-kotlin")
}

fn is_gradle_try_boilerplate(trimmed: &str) -> bool {
    trimmed == "* Try:"
        || trimmed.starts_with("> Run with --stacktrace")
        || trimmed.starts_with("> Run with --info or --debug")
        || trimmed.starts_with("> Run with --scan")
        || trimmed.starts_with("> Get more help at https://help.gradle.org")
}

fn is_noise_line(trimmed: &str, exit_code: i32) -> bool {
    if FONT_TREE_SHAKE_RE.is_match(trimmed)
        || PROGRESS_NOISE_RE.is_match(trimmed)
        || JAVA_NOTE_RE.is_match(trimmed)
        || is_gradle_try_boilerplate(trimmed)
    {
        return true;
    }
    if trimmed.starts_with("> Task ") && (exit_code == 0 || !trimmed.ends_with("FAILED")) {
        return true;
    }
    false
}

pub fn filter_flutter_build_with_exit(raw: &str, exit_code: i32) -> String {
    let clean = strip_ansi(raw);
    if clean.trim().is_empty() {
        return String::new();
    }

    let lines: Vec<&str> = clean.split('\n').map(collapse_cr).collect();

    let mut warnings: Vec<String> = Vec::new();
    let mut artifacts: Vec<String> = Vec::new();
    let mut kept_lines: Vec<String> = Vec::new();
    let mut dropped_any_noise = false;
    let mut in_kgp_block = false;
    let mut in_gradle_try_block = false;

    for line in lines {
        let trimmed = line.trim();

        if let Some(caps) = KGP_WARNING_RE.captures(trimmed) {
            warnings.push(format!("warning: KGP plugins: {}", caps[1].trim()));
            in_kgp_block = true;
            dropped_any_noise = true;
            continue;
        }

        if in_kgp_block {
            if is_kgp_boilerplate_line(trimmed) {
                dropped_any_noise = true;
                continue;
            }
            in_kgp_block = false;
        }

        if trimmed == "* Try:" {
            in_gradle_try_block = true;
            dropped_any_noise = true;
            continue;
        }

        if in_gradle_try_block {
            if trimmed.is_empty() || is_gradle_try_boilerplate(trimmed) {
                dropped_any_noise = true;
                continue;
            }
            in_gradle_try_block = false;
        }

        if trimmed.is_empty() {
            if exit_code != 0 && !kept_lines.is_empty() && !kept_lines.last().unwrap().is_empty() {
                kept_lines.push(String::new());
            }
            continue;
        }

        if ARTIFACT_BUILT_RE.is_match(trimmed) {
            artifacts.push(trimmed.to_string());
            continue;
        }

        if is_noise_line(trimmed, exit_code) {
            dropped_any_noise = true;
            continue;
        }

        kept_lines.push(line.trim_end().to_string());
    }

    while kept_lines.last().is_some_and(|l| l.is_empty()) {
        kept_lines.pop();
    }

    let mut out: Vec<String> = Vec::new();

    if !warnings.is_empty() {
        let shown = warnings.len().min(MAX_WARNINGS);
        out.extend(warnings[..shown].iter().cloned());
        if warnings.len() > MAX_WARNINGS {
            out.push(format!(
                "... (+{} more warnings)",
                warnings.len() - MAX_WARNINGS
            ));
        }
    }

    if exit_code == 0 {
        if !artifacts.is_empty() {
            out.extend(artifacts);
        } else if !kept_lines.is_empty() {
            let shown = kept_lines.len().min(MAX_WARNINGS);
            out.extend(kept_lines[..shown].iter().cloned());
            if kept_lines.len() > MAX_WARNINGS {
                out.push(format!(
                    "... (+{} more lines)",
                    kept_lines.len() - MAX_WARNINGS
                ));
            }
        } else if !dropped_any_noise {
            return clean.trim().to_string();
        }
    } else {
        if !artifacts.is_empty() {
            out.extend(artifacts);
        }
        let error_blocks = group_error_blocks(&kept_lines);
        if !error_blocks.is_empty() {
            let shown = error_blocks.len().min(MAX_ERROR_BLOCKS);
            for block in &error_blocks[..shown] {
                for l in block.iter().take(MAX_LINES_PER_ERROR_BLOCK) {
                    out.push(l.clone());
                }
                if block.len() > MAX_LINES_PER_ERROR_BLOCK {
                    out.push(format!(
                        "  ... (+{} more lines)",
                        block.len() - MAX_LINES_PER_ERROR_BLOCK
                    ));
                }
            }
            if error_blocks.len() > MAX_ERROR_BLOCKS {
                out.push(format!(
                    "... (+{} more errors)",
                    error_blocks.len() - MAX_ERROR_BLOCKS
                ));
            }
        }
    }

    if out.is_empty() {
        return clean.trim().to_string();
    }

    let result = out.join("\n");
    guard::never_worse(raw, &result).to_string()
}

fn group_error_blocks(lines: &[String]) -> Vec<Vec<String>> {
    let mut blocks: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();

    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !current.is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
            continue;
        }
        if ERROR_START_RE.is_match(trimmed) && !current.is_empty() {
            blocks.push(std::mem::take(&mut current));
        }
        current.push(line.clone());
    }

    if !current.is_empty() {
        blocks.push(current);
    }

    blocks
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::arg_tokenizer::{TokenKind, assert_takes_value_table};
    use crate::core::tracking::estimate_tokens;

    const BUILD_APK_RAW: &str =
        include_str!("../../../tests/fixtures/flutter/flutter_build_apk_raw.txt");

    fn to_strings(slice: &[&str]) -> Vec<String> {
        slice.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_build_grammar_matches_its_table() {
        assert_takes_value_table(
            &BUILD_GRAMMAR,
            &[
                (TokenKind::Short, &["t", "D"], Some(ValueSpec::value())),
                (
                    TokenKind::Long,
                    &[
                        "flavor",
                        "target",
                        "dart-define",
                        "dart-define-from-file",
                        "build-name",
                        "build-number",
                        "split-debug-info",
                        "target-platform",
                        "ExportOptionsPlist",
                        "export-options-plist",
                        "export-method",
                        "base-href",
                        "pwa-strategy",
                        "web-renderer",
                        "optimization-level",
                        "android-project-arg",
                    ],
                    Some(ValueSpec::value()),
                ),
                (TokenKind::Short, &["h", "v"], None),
                (
                    TokenKind::Long,
                    &[
                        "help",
                        "verbose",
                        "release",
                        "debug",
                        "profile",
                        "tree-shake-icons",
                        "no-tree-shake-icons",
                        "split-per-abi",
                        "obfuscate",
                        "pub",
                        "no-pub",
                        "codesign",
                        "no-codesign",
                        "wasm",
                        "source-maps",
                        "no-source-maps",
                        "analyze-size",
                        "config-only",
                    ],
                    None,
                ),
            ],
        );
    }

    #[test]
    fn test_should_passthrough_on_help_and_verbose() {
        assert!(should_passthrough(&to_strings(&["apk", "-h"])));
        assert!(should_passthrough(&to_strings(&["apk", "--help"])));
        assert!(should_passthrough(&to_strings(&["apk", "-v"])));
        assert!(should_passthrough(&to_strings(&["ios", "--verbose"])));
        assert!(!should_passthrough(&to_strings(&["apk", "--release"])));
        assert!(!should_passthrough(&to_strings(&[
            "apk",
            "--flavor",
            "prod",
            "--dart-define=ENV=prod",
        ])));
    }

    #[test]
    fn test_filter_build_apk_fixture_and_savings() {
        let out = filter_flutter_build_with_exit(BUILD_APK_RAW, 0);
        assert_eq!(
            out,
            "warning: KGP plugins: camera_android_camerax\n\
             √ Built build\\app\\outputs\\flutter-apk\\app-release.apk (95.0MB)"
        );

        let raw_tokens = estimate_tokens(BUILD_APK_RAW);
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
    fn test_filter_build_unix_checkmark_and_web_progress() {
        let raw = "\
Resolving dependencies... (1.1s)
Got dependencies!
Compiling lib/main.dart for the Web...                             18.4s
Font asset \"MaterialIcons-Regular.otf\" was tree-shaken, reducing it from 1645184 to 12000 bytes (99.3% reduction).
✓ Built build/web
";
        let out = filter_flutter_build_with_exit(raw, 0);
        assert_eq!(out, "✓ Built build/web");
    }

    #[test]
    fn test_filter_build_failure_preserves_errors_and_strips_gradle_try() {
        let raw = "\
Running Gradle task 'assembleRelease'...
> Task :app:compileFlutterBuildRelease
lib/main.dart:42:15: Error: The method 'missingFn' isn't defined for the type 'MyApp'.
 - 'MyApp' is from 'package:mobile/main.dart' ('lib/main.dart').
      child: missingFn(),
             ^^^^^^^^^
Target kernel_snapshot_program failed: Exception

FAILURE: Build failed with an exception.

* What went wrong:
Execution failed for task ':app:compileFlutterBuildRelease'.
> Process 'command 'flutter'' finished with non-zero exit value 1

* Try:
> Run with --stacktrace option to get the stack trace.
> Run with --info or --debug option to get more log output.
> Run with --scan to get full insights.
> Get more help at https://help.gradle.org.

BUILD FAILED in 14s
";
        let out = filter_flutter_build_with_exit(raw, 1);
        assert!(
            out.contains("lib/main.dart:42:15: Error: The method 'missingFn'"),
            "Dart compile error must be preserved:\n{out}"
        );
        assert!(
            out.contains("FAILURE: Build failed with an exception."),
            "Gradle FAILURE must be preserved:\n{out}"
        );
        assert!(
            out.contains("Execution failed for task ':app:compileFlutterBuildRelease'."),
            "failing Gradle task must be preserved:\n{out}"
        );
        assert!(
            out.contains("BUILD FAILED in 14s"),
            "BUILD FAILED line must be preserved:\n{out}"
        );
        assert!(
            !out.contains("* Try:")
                && !out.contains("--stacktrace")
                && !out.contains("help.gradle.org"),
            "Gradle Try boilerplate must be stripped:\n{out}"
        );
        assert!(
            !out.contains("Running Gradle task"),
            "Gradle progress chatter must be stripped:\n{out}"
        );
    }

    #[test]
    fn test_filter_build_empty_and_unrecognized() {
        assert_eq!(filter_flutter_build_with_exit("", 0), "");
        assert_eq!(filter_flutter_build_with_exit("  \n", 0), "");
        let unknown = "Custom build hook output";
        assert_eq!(filter_flutter_build_with_exit(unknown, 0), unknown);
    }
}
