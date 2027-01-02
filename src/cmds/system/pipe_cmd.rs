use anyhow::Result;
use regex::Regex;
use std::io::Read;
use std::sync::LazyLock;

use crate::cmds::python::pytest_cmd::filter_pytest_output;
use crate::cmds::rust::cargo_cmd::filter_cargo_test;
use crate::core::guard::never_worse;
use crate::core::stream::RAW_CAP;
use crate::core::truncate::{CAP_LIST, CAP_WARNINGS};

const MAX_PIPE_MATCHES: usize = CAP_WARNINGS;
const MAX_PIPE_FILES: usize = CAP_WARNINGS;
const MAX_PIPE_DIRS: usize = CAP_LIST;

pub fn resolve_filter(name: &str) -> Option<fn(&str) -> String> {
    match name {
        "cargo-test" | "cargo" => Some(cargo_test_wrapper),
        "pytest" => Some(pytest_wrapper),
        "go-test" => Some(go_test_wrapper),
        "go-build" => Some(crate::cmds::go::go_cmd::filter_go_build),
        "ctest" => Some(crate::cmds::system::ctest_cmd::filter_ctest_output),
        "tsc" => Some(crate::cmds::js::tsc_cmd::filter_tsc_output),
        "vitest" => Some(vitest_wrapper),
        "grep" | "rg" => Some(grep_wrapper),
        "find" | "fd" => Some(find_wrapper),
        "git-log" => Some(git_log_wrapper),
        "git-diff" => Some(git_diff_wrapper),
        "git-status" => Some(git_status_wrapper),
        "log" => Some(log_wrapper),
        "mypy" => Some(crate::cmds::python::mypy_cmd::filter_mypy_output),
        "ruff-check" => Some(crate::cmds::python::ruff_cmd::filter_ruff_check_json),
        "ruff-format" => Some(crate::cmds::python::ruff_cmd::filter_ruff_format),
        "sqlfluff-lint" => Some(crate::cmds::python::sqlfluff_cmd::filter_sqlfluff_lint_json),
        "prettier" => Some(crate::cmds::js::prettier_cmd::filter_prettier_output),
        "phpunit" => Some(crate::cmds::php::phpunit_cmd::filter_phpunit_output),
        "pest" | "paratest" | "php-test" => {
            Some(crate::cmds::php::test_output::filter_test_runner_output)
        }
        "ecs" => Some(crate::cmds::php::ecs_cmd::filter_ecs_output),
        "phpstan" => Some(phpstan_wrapper),
        "pint" => Some(pint_wrapper),
        _ => None,
    }
}

// Explicit pipe input can interleave reports with arbitrary diagnostics. Only
// give the lossy reducers complete runs of known boilerplate. Leave the last
// line ending outside the replacement so adjacent records stay separate.
fn summarize_run(raw: &str, filter: fn(&str) -> String) -> String {
    let mut summary = filter(raw);
    summary.truncate(summary.trim_end().len());
    if summary.is_empty() || summary.len() >= raw.len() {
        return raw.to_string();
    }
    summary
}

fn pytest_wrapper(input: &str) -> String {
    static QUIET: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?mR)^(?:\.+(?: +\[ *[0-9]+%\])?\r?\n)*",
            r"(?:=+ )?([1-9][0-9]*) passed in [0-9]+(?:\.[0-9]+)?s(?: =+)?$",
        ))
        .expect("valid quiet pytest report")
    });
    QUIET
        .replace_all(input, |caps: &regex::Captures<'_>| {
            // The pytest parser treats an unparseable count as zero tests.
            if caps[1].parse::<usize>().is_err() {
                return caps[0].to_string();
            }
            summarize_run(&caps[0], filter_pytest_output)
        })
        .into_owned()
}

fn cargo_test_wrapper(input: &str) -> String {
    static QUIET: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?mR)^(?:\.+\r?\n)*test result: ok\. [0-9]+ passed; 0 failed; ",
            r"[0-9]+ ignored; 0 measured; [0-9]+ filtered out(?:; finished in [0-9]+(?:\.[0-9]+)?s)?$",
        ))
        .expect("valid quiet cargo test report")
    });
    QUIET
        .replace_all(input, |caps: &regex::Captures<'_>| {
            summarize_run(&caps[0], filter_cargo_test)
        })
        .into_owned()
}

fn log_wrapper(input: &str) -> String {
    // Even a single INFO word can be a diagnostic. Count exact repeats of
    // liveness messages in place, without reporting totals for the whole log.
    static HEARTBEAT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(?:[0-9]{4}-[0-9]{2}-[0-9]{2}[T ][0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]+)?Z? )?",
            r"INFO (?:heartbeat|keepalive)$",
        ))
        .expect("valid heartbeat line")
    });
    let mut lines = input.split_inclusive('\n').peekable();
    let mut output = String::new();
    while let Some(line) = lines.next() {
        if lines.peek() == Some(&line) && HEARTBEAT.is_match(line.trim_end()) {
            let mut count = 1;
            while lines.next_if_eq(&line).is_some() {
                count += 1;
            }
            output.push_str(&format!("[×{count}] "));
        }
        output.push_str(line);
    }
    output
}

fn go_test_wrapper(input: &str) -> String {
    crate::cmds::go::go_cmd::filter_go_test_pipe(input)
}

fn git_status_wrapper(input: &str) -> String {
    crate::cmds::git::git_cmd::format_status_output(input)
}

fn git_log_wrapper(input: &str) -> String {
    crate::cmds::git::git_cmd::filter_log_output(input, 50, false)
}

fn git_diff_wrapper(input: &str) -> String {
    crate::cmds::git::git_cmd::compact_diff(input, 200)
}

fn phpstan_wrapper(input: &str) -> String {
    // Runner forces --format=json; piped output may be either JSON or the
    // default human table. Pick by content.
    if input.trim_start().starts_with('{') {
        crate::cmds::php::phpstan_cmd::filter_phpstan_json(input)
    } else {
        crate::cmds::php::phpstan_cmd::filter_phpstan_text(input)
    }
}

fn pint_wrapper(input: &str) -> String {
    if input.trim_start().starts_with('{') {
        crate::cmds::php::pint_cmd::filter_pint_json(input)
    } else {
        crate::core::utils::fallback_tail(input, "pint", 60)
    }
}

fn vitest_wrapper(input: &str) -> String {
    use crate::cmds::js::vitest_cmd::VitestParser;
    use crate::parser::{FormatMode, OutputParser, TokenFormatter};
    let result = VitestParser::parse(input);
    match result {
        crate::parser::ParseResult::Full(data) => data.format(FormatMode::Compact),
        crate::parser::ParseResult::Degraded(data, _) => data.format(FormatMode::Compact),
        crate::parser::ParseResult::Passthrough(raw) => raw,
    }
}

fn parse_pipe_grep_line(line: &str) -> Option<(&str, &str, &str)> {
    let bytes = line.as_bytes();
    let search_start = if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        2
    } else {
        0
    };

    let rel_colon = line[search_start..].find(':')?;
    let colon1 = search_start + rel_colon;
    let file = &line[..colon1];
    if file.is_empty() || (search_start == 2 && colon1 <= 3) {
        return None;
    }

    let rest = &line[colon1 + 1..];
    let (line_num, content) = rest.split_once(':')?;
    if line_num.parse::<usize>().is_ok() {
        Some((file, line_num, content))
    } else {
        None
    }
}

fn pipe_grep_slug(idx: usize, path: &str) -> String {
    let cleaned: String = path
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let tail = &cleaned[cleaned.len().saturating_sub(32)..];
    format!("pipe_grep_{}_{}", idx, tail)
}

fn grep_wrapper(input: &str) -> String {
    use std::collections::HashMap;

    let mut by_file: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
    let mut total = 0;

    for line in input.lines() {
        if let Some((file, line_num, content)) = parse_pipe_grep_line(line) {
            total += 1;
            by_file.entry(file).or_default().push((line_num, content));
        }
    }

    if total == 0 {
        return input.to_string();
    }

    let mut out = format!("{} matches in {}F:\n\n", total, by_file.len());
    let mut files: Vec<_> = by_file.iter().collect();
    files.sort_by_key(|(f, _)| *f);

    for (idx, (file, matches)) in files.into_iter().enumerate() {
        out.push_str(&format!("[file] {} ({}):\n", file, matches.len()));
        for (line_num, content) in matches.iter().take(MAX_PIPE_MATCHES) {
            out.push_str(&format!("  {:>4}: {}\n", line_num, content.trim()));
        }
        if matches.len() > MAX_PIPE_MATCHES {
            let remaining = matches.len() - MAX_PIPE_MATCHES;
            let mut full_block = String::new();
            for (line_num, content) in matches {
                full_block.push_str(&format!("{}:{}:{}\n", file, line_num, content));
            }
            let slug = pipe_grep_slug(idx, file);
            match crate::core::tee::force_tee_tail_hint(&full_block, &slug, MAX_PIPE_MATCHES + 1) {
                Some(hint) => out.push_str(&format!("  +{} {}\n", remaining, hint)),
                None => out.push_str(&format!("  +{}\n", remaining)),
            }
        }
        out.push('\n');
    }

    out
}

fn find_wrapper(input: &str) -> String {
    use std::collections::HashMap;

    let paths: Vec<&str> = input.lines().filter(|l| !l.trim().is_empty()).collect();

    if paths.is_empty() {
        return input.to_string();
    }

    let mut by_dir: HashMap<&str, Vec<&str>> = HashMap::new();

    for path in &paths {
        let dir = match path.rfind('/') {
            Some(pos) => &path[..pos],
            None => ".",
        };
        let name = match path.rfind('/') {
            Some(pos) => &path[pos + 1..],
            None => path,
        };
        by_dir.entry(dir).or_default().push(name);
    }

    let mut out = format!("{} files in {} dirs:\n\n", paths.len(), by_dir.len());
    let mut dirs: Vec<_> = by_dir.iter().collect();
    dirs.sort_by_key(|(d, _)| *d);

    for (dir, files) in dirs.iter().take(MAX_PIPE_DIRS) {
        out.push_str(&format!("{}/  ({})\n", dir, files.len()));
        for f in files.iter().take(MAX_PIPE_FILES) {
            out.push_str(&format!("  {}\n", f));
        }
        if files.len() > MAX_PIPE_FILES {
            out.push_str(&format!("  +{}\n", files.len() - MAX_PIPE_FILES));
        }
    }

    if dirs.len() > MAX_PIPE_DIRS {
        out.push_str(&format!("\n+{} more dirs\n", dirs.len() - MAX_PIPE_DIRS));
    }

    out
}

pub fn auto_detect_filter(input: &str) -> fn(&str) -> String {
    let end = input.len().min(1024);
    // Avoid panic: byte 1024 may fall inside a multi-byte UTF-8 char
    let end = input.floor_char_boundary(end);
    let first_1k = &input[..end];

    if first_1k.contains("test result:") && first_1k.contains("passed;") {
        return filter_cargo_test;
    }

    if first_1k.contains("=== test session starts") {
        return filter_pytest_output;
    }

    if crate::cmds::system::ctest_cmd::looks_like_ctest_output(first_1k) {
        return crate::cmds::system::ctest_cmd::filter_ctest_output;
    }

    let first_trimmed = first_1k.trim_start();

    // phpunit banner: "PHPUnit X.Y.Z by Sebastian Bergmann and contributors."
    // Anchor to the leading "PHPUnit " token so a LICENSE/composer/`git log`
    // that merely mentions the author isn't misrouted here.
    if first_trimmed.starts_with("PHPUnit ") && first_1k.contains("by Sebastian Bergmann") {
        return crate::cmds::php::phpunit_cmd::filter_phpunit_output;
    }

    if crate::cmds::go::go_cmd::is_go_test_json(input)
        || (first_trimmed.starts_with('{') && first_1k.contains("\"Action\""))
    {
        return go_test_wrapper;
    }

    if first_1k.contains(": error:") && first_1k.contains(".py:") {
        return crate::cmds::python::mypy_cmd::filter_mypy_output;
    }

    // grep/rg: lines matching file:number:content
    if first_1k
        .lines()
        .take(5)
        .filter(|l| !l.trim().is_empty())
        .any(|l| parse_pipe_grep_line(l).is_some())
    {
        return grep_wrapper;
    }

    if first_1k.contains("\"testResults\"") || first_1k.contains("\"numTotalTests\"") {
        return vitest_wrapper;
    }

    // find/fd: all non-empty lines look like file paths, minimum 3 lines
    let path_like_lines: usize = first_1k
        .lines()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty()
                && !t.contains(':')
                && (t.starts_with('.') || t.starts_with('/') || t.contains('/'))
        })
        .count();
    let nonempty_lines: usize = first_1k.lines().filter(|l| !l.trim().is_empty()).count();
    if nonempty_lines >= 3 && path_like_lines == nonempty_lines {
        return find_wrapper;
    }

    identity_filter
}

fn identity_filter(input: &str) -> String {
    input.to_string()
}

fn apply_filter(filter_fn: fn(&str) -> String, input: &str) -> String {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| filter_fn(input))).unwrap_or_else(
        |_| {
            eprintln!("[rtk] warning: filter panicked — passing through raw output");
            input.to_string()
        },
    )
}

pub fn run(filter_name: Option<&str>, passthrough: bool) -> Result<()> {
    if passthrough {
        std::io::copy(&mut std::io::stdin(), &mut std::io::stdout())
            .map_err(|e| anyhow::anyhow!("Failed to relay stdin: {}", e))?;
        return Ok(());
    }

    let mut buf = String::new();
    std::io::stdin()
        .take((RAW_CAP + 1) as u64)
        .read_to_string(&mut buf)
        .map_err(|e| anyhow::anyhow!("Failed to read stdin: {}", e))?;
    if buf.len() > RAW_CAP {
        anyhow::bail!("stdin exceeds {} byte limit", RAW_CAP);
    }

    let filter_fn = match filter_name {
        Some(name) => resolve_filter(name).ok_or_else(|| {
            anyhow::anyhow!(
                "Unknown filter '{}'. Available: cargo-test, pytest, go-test, go-build, \
                 ctest, tsc, vitest, grep, rg, find, fd, git-log, git-diff, git-status, \
                 log, mypy, ruff-check, ruff-format, sqlfluff-lint, prettier, phpunit, pest, \
                 paratest, php-test, ecs, phpstan, pint",
                name
            )
        })?,
        None => auto_detect_filter(&buf),
    };

    let output = apply_filter(filter_fn, &buf);
    let shown = never_worse(&buf, &output);
    print!("{}", shown);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_auto_detect_phpunit_banner() {
        // The phpunit banner must route to the phpunit filter with no -f flag.
        let input = "PHPUnit 11.0.0 by Sebastian Bergmann and contributors.\n\n\
                     ...  3 / 3 (100%)\n\nOK (3 tests, 5 assertions)\n";
        let f = auto_detect_filter(input);
        let out = f(input);
        assert!(out.starts_with("PHPUnit:"), "out={}", out);
    }

    #[test]
    fn test_auto_detect_phpunit_not_misrouted_by_author_mention() {
        // Text that merely mentions the author (LICENSE, git log, composer meta)
        // must pass through untouched, not route to the phpunit filter.
        let input = "commit abc123\nAuthor: written by Sebastian Bergmann and contributors\n\n    Update changelog\n";
        let f = auto_detect_filter(input);
        let out = f(input);
        assert_eq!(out, input, "should pass through unchanged, got: {}", out);
    }

    #[test]
    fn test_pipe_pytest_strips_ansi_before_parsing() {
        // A colored pytest summary must not be reported as "No tests collected".
        let input = "\u{1b}[32m===== \u{1b}[32m\u{1b}[1m12 passed\u{1b}[0m\u{1b}[32m in 21.90s\u{1b}[0m\u{1b}[32m =====\u{1b}[0m\n";
        let f = resolve_filter("pytest").expect("pytest filter must exist");
        let out = f(input);
        assert!(out.contains("12 passed"), "out={}", out);
        assert!(!out.contains("No tests collected"), "out={}", out);
    }

    #[test]
    fn explicit_filters_still_shrink_quiet_runs() {
        use crate::core::tracking::estimate_tokens;

        let pytest = concat!(
            "........................................................................ [ 90%]\n",
            "........                                                                 [100%]\n",
            "80 passed in 0.02s\n",
        );
        let cargo = concat!(
            "\nrunning 54 tests\n",
            "......................................................\n",
            "test result: ok. 54 passed; 0 failed; 0 ignored; 0 measured; 5229 filtered out; finished in 0.04s\n\n",
        );
        let log = "INFO heartbeat\n".repeat(40);
        for (filter, input, expected) in [
            ("pytest", pytest, "Pytest: 80 passed in 0.02s\n"),
            (
                "cargo-test",
                cargo,
                "\nrunning 54 tests\ncargo test: 54 passed, 5229 filtered out (1 suite, 0.04s)\n\n",
            ),
            ("log", log.as_str(), "[×40] INFO heartbeat\n"),
        ] {
            let shown = resolve_filter(filter).expect("known filter")(input);
            assert_eq!(shown, expected);
            assert!(estimate_tokens(&shown) * 5 <= estimate_tokens(input) * 4);
        }
    }

    #[test]
    fn explicit_filters_leave_unrecognized_and_short_runs_intact() {
        for (filter, input) in [
            ("pytest", "..... [100%]\n2 passed in 0.02s session=abc\n"),
            (
                "pytest",
                "..... [100%]\n99999999999999999999999999999 passed in 0.02s\n",
            ),
            (
                "cargo",
                "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; src/lib.rs:3\n",
            ),
            ("log", "INFO ready\nINFO ready\n"),
        ] {
            let f = resolve_filter(filter).expect("known filter");
            assert_eq!(f(""), "");
            assert_eq!(f(input), input);
        }
    }

    #[test]
    fn test_resolve_filter_phpunit() {
        assert!(resolve_filter("phpunit").is_some());
    }

    #[test]
    fn test_resolve_filter_cargo_test() {
        let f = resolve_filter("cargo-test").expect("cargo-test filter must exist");
        let out = f("test result: ok. 5 passed; 0 failed");
        assert!(
            out.contains("passed") || out.contains("PASS"),
            "out={}",
            out
        );
    }

    #[test]
    fn test_resolve_filter_cargo_alias() {
        assert!(resolve_filter("cargo").is_some());
    }

    #[test]
    fn test_resolve_filter_grep() {
        let f = resolve_filter("grep").expect("grep filter must exist");
        let input = "src/main.rs:42:fn main() {\nsrc/lib.rs:10:pub fn helper() {}\n";
        let out = f(input);
        assert!(
            out.contains("main.rs") || out.contains("matches"),
            "out={}",
            out
        );
    }

    #[test]
    fn test_resolve_filter_rg_alias() {
        assert!(resolve_filter("rg").is_some());
    }

    #[test]
    fn test_resolve_filter_pytest() {
        assert!(resolve_filter("pytest").is_some());
    }

    #[test]
    fn go_test_wrapper_preserves_non_event_input() {
        for input in [
            "",
            " \n\t\n",
            "ok  \texample.com/proj\t0.001s\nFAIL\texample.com/other\t0.002s\n",
            r#"{"Action":"pass"}"#,
            r#"{"Action":"unknown","Package":"example.com/proj"}"#,
            r#"{"Action":"output","Package":"example.com/proj","Output":42}"#,
            r#"{"Action":"output","Package":"example.com/proj","message":"setup failed"}"#,
            r#"{"Action":"build-output","ImportPath":"example.com/proj","message":"compile failed"}"#,
        ] {
            assert_eq!(go_test_wrapper(input), input);
        }
    }

    #[test]
    fn go_test_wrapper_keeps_build_event_filtering() {
        let input = concat!(
            "{\"Action\":\"build-output\",\"ImportPath\":\"example.com/proj\",\"Output\":\"main.go:4: undefined: missing\\n\"}\n",
            "{\"Action\":\"build-fail\",\"ImportPath\":\"example.com/proj\"}\n",
            "{\"Action\":\"fail\",\"Package\":\"example.com/proj\",\"FailedBuild\":\"example.com/proj\"}\n",
        );
        let shown = go_test_wrapper(input);
        assert!(shown.contains("main.go:4: undefined: missing"), "{shown}");
        assert_ne!(shown, input);
    }

    #[test]
    fn test_resolve_filter_go_test() {
        assert!(resolve_filter("go-test").is_some());
    }

    #[test]
    fn test_resolve_filter_ctest() {
        assert!(resolve_filter("ctest").is_some());
    }

    #[test]
    fn test_resolve_filter_tsc() {
        assert!(resolve_filter("tsc").is_some());
    }

    #[test]
    fn test_resolve_filter_vitest() {
        assert!(resolve_filter("vitest").is_some());
    }

    #[test]
    fn test_resolve_filter_git_log() {
        assert!(resolve_filter("git-log").is_some());
    }

    #[test]
    fn test_resolve_filter_git_diff() {
        assert!(resolve_filter("git-diff").is_some());
    }

    #[test]
    fn test_resolve_filter_git_status() {
        assert!(resolve_filter("git-status").is_some());
    }

    #[test]
    fn test_resolve_filter_log() {
        assert!(resolve_filter("log").is_some());
    }

    #[test]
    fn test_resolve_filter_unknown_returns_none() {
        assert!(resolve_filter("nonexistent-filter").is_none());
    }

    #[test]
    fn test_auto_detect_cargo_test() {
        let input = "test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured\n";
        let f = auto_detect_filter(input);
        let out = f(input);
        assert!(!out.is_empty());
    }

    #[test]
    fn test_auto_detect_pytest() {
        let input = "=== test session starts ===\ncollected 3 items\n";
        let f = auto_detect_filter(input);
        let out = f(input);
        assert!(!out.is_empty());
    }

    #[test]
    fn test_auto_detect_grep_format() {
        let input = "src/main.rs:42:fn main() {\nsrc/lib.rs:10:pub fn helper() {}\n";
        let f = auto_detect_filter(input);
        let out = f(input);
        assert!(!out.is_empty());
    }

    #[test]
    fn test_auto_detect_go_test_ndjson() {
        let input = r#"{"Time":"2024-01-01T00:00:00Z","Action":"run","Package":"example/pkg"}
{"Time":"2024-01-01T00:00:01Z","Action":"pass","Package":"example/pkg","Elapsed":0.5}
"#;
        let f = auto_detect_filter(input);
        let out = f(input);
        assert!(!out.is_empty());
    }

    #[test]
    fn test_auto_detect_ctest() {
        let input = "Internal ctest changing into directory: /tmp/build\n\
Test project /tmp/build\n\
1/1 Test #1: smoke ...........................   Passed    0.01 sec\n\
100% tests passed, 0 tests failed out of 1\n\
Total Test time (real) =   0.01 sec\n";
        let f = auto_detect_filter(input);
        let out = f(input);
        assert!(out.contains("ctest: 1/1 passed"), "out={}", out);
    }

    #[test]
    fn test_auto_detect_ctest_without_tests() {
        let input = "Test project /tmp/build\nNo tests were found!!!\n";
        let f = auto_detect_filter(input);

        assert_eq!(f(input), "ctest: no tests found");
    }

    #[test]
    fn test_auto_detect_ctest_before_summary_enters_first_kilobyte() {
        let mut input = String::from("Test project /tmp/build\n");
        for index in 1..=40 {
            input.push_str(&format!(
                "{index}/40 Test #{index}: case_{index} ...........................   Passed    0.01 sec\n"
            ));
        }
        input.push_str("100% tests passed, 0 tests failed out of 40\n");

        let f = auto_detect_filter(&input);
        let out = f(&input);

        assert!(out.contains("ctest: 40/40 passed"), "out={out}");
    }

    #[test]
    fn test_auto_detect_ctest_rejects_keyword_only_output() {
        let input = "Test project migration status\nTest # notes\n100% tests passed\n";
        let f = auto_detect_filter(input);

        assert_eq!(f(input), input);
    }

    #[test]
    fn test_auto_detect_unknown_returns_identity() {
        let input = "some random text that doesn't match any filter pattern\n";
        let f = auto_detect_filter(input);
        let out = f(input);
        assert_eq!(out, input);
    }

    #[test]
    fn test_git_log_wrapper() {
        let input = "abc1234 Fix bug in parser (2 days ago) <alice>\n\
                     def5678 Add new feature (3 days ago) <bob>\n";
        let out = git_log_wrapper(input);
        assert!(!out.is_empty());
    }

    #[test]
    fn test_git_diff_wrapper() {
        let input = "diff --git a/src/main.rs b/src/main.rs\n\
                     --- a/src/main.rs\n\
                     +++ b/src/main.rs\n\
                     @@ -1,3 +1,4 @@\n\
                     +// new comment\n\
                      fn main() {}\n";
        let out = git_diff_wrapper(input);
        assert!(!out.is_empty());
    }

    #[test]
    fn test_resolve_filter_find() {
        let f = resolve_filter("find").expect("find filter must exist");
        let input = "./src/main.rs\n./src/lib.rs\n./tests/foo.rs\n";
        let out = f(input);
        assert!(out.contains("3 files"), "out={}", out);
    }

    #[test]
    fn test_resolve_filter_fd_alias() {
        assert!(resolve_filter("fd").is_some());
    }

    #[test]
    fn test_auto_detect_find_paths() {
        let input = "./src/main.rs\n./src/lib.rs\n./src/cmd/mod.rs\n./tests/foo.rs\n";
        let f = auto_detect_filter(input);
        let out = f(input);
        assert!(out.contains("4 files"), "out={}", out);
    }

    #[test]
    fn test_auto_detect_find_absolute_paths() {
        let input = "/home/user/src/main.rs\n/home/user/src/lib.rs\n/home/user/tests/foo.rs\n";
        let f = auto_detect_filter(input);
        let out = f(input);
        assert!(out.contains("3 files"), "out={}", out);
    }

    #[test]
    fn test_auto_detect_find_not_triggered_for_few_lines() {
        let input = "./src/main.rs\n./src/lib.rs\n";
        let f = auto_detect_filter(input);
        let out = f(input);
        assert_eq!(out, input);
    }

    #[test]
    fn test_auto_detect_find_not_triggered_for_grep_output() {
        let input = "src/main.rs:42:fn main() {\nsrc/lib.rs:10:pub fn helper() {}\nsrc/a.rs:1:x\n";
        let f = auto_detect_filter(input);
        let out = f(input);
        assert!(
            !out.contains("files"),
            "should not trigger find filter: out={}",
            out
        );
    }

    #[test]
    fn test_auto_detect_empty_input_is_identity() {
        let f = auto_detect_filter("");
        let out = f("");
        assert_eq!(out, "");
    }

    #[test]
    fn test_auto_detect_multibyte_at_1024_boundary() {
        // Build input where byte 1024 falls inside a multi-byte char (é = 2 bytes)
        let mut input = "a".repeat(1023);
        input.push('é'); // 2-byte char starting at byte 1023, ends at 1025
        let f = auto_detect_filter(&input);
        let out = f(&input);
        assert_eq!(out, input);
    }

    #[test]
    fn test_auto_detect_single_line_unknown() {
        let input = "hello world\n";
        let f = auto_detect_filter(input);
        let out = f(input);
        assert_eq!(out, input);
    }

    #[test]
    fn test_resolve_filter_go_build() {
        assert!(resolve_filter("go-build").is_some());
    }

    #[test]
    fn test_resolve_filter_mypy() {
        assert!(resolve_filter("mypy").is_some());
    }

    #[test]
    fn test_resolve_filter_ruff_check() {
        assert!(resolve_filter("ruff-check").is_some());
    }

    #[test]
    fn test_resolve_filter_ruff_format() {
        assert!(resolve_filter("ruff-format").is_some());
    }

    #[test]
    fn test_resolve_filter_sqlfluff_lint() {
        assert!(resolve_filter("sqlfluff-lint").is_some());
    }

    #[test]
    fn test_resolve_filter_prettier() {
        assert!(resolve_filter("prettier").is_some());
    }

    #[test]
    fn test_panicking_filter_returns_passthrough() {
        fn panicking_filter(_input: &str) -> String {
            panic!("filter bug");
        }
        let input = "some output\n";
        let result = super::apply_filter(panicking_filter, input);
        assert_eq!(result, input);
    }

    fn count_tokens(s: &str) -> usize {
        s.split_whitespace().count()
    }

    #[test]
    fn test_grep_wrapper_token_savings() {
        // Realistic rg output: 200 matches across 10 files (20 per file → 10 shown + truncation)
        let mut input = String::new();
        for file_idx in 1..=10 {
            for line in 1..=20 {
                input.push_str(&format!(
                    "src/cmds/module{}/handler.rs:{}:    let result = process_request(ctx, &payload).await?;\n",
                    file_idx, line * 10
                ));
            }
        }
        let tmp = crate::core::test_isolation::tempdir();
        let output = crate::core::test_isolation::with_root(tmp.path(), || grep_wrapper(&input));
        let savings = 100.0 - (count_tokens(&output) as f64 / count_tokens(&input) as f64 * 100.0);
        assert!(
            savings >= 40.0, // TODO: grep pipe filter below 60% target — improve grouping
            "grep filter: expected ≥40% savings, got {:.1}% (in={}, out={})",
            savings,
            count_tokens(&input),
            count_tokens(&output)
        );
    }

    #[test]
    fn test_find_wrapper_token_savings() {
        // Realistic find output: 500 files across 30 dirs (20-dir cap + 10-file cap both trigger)
        let mut input = String::new();
        for dir in 1..=30 {
            for file in 1..=17 {
                input.push_str(&format!(
                    "./src/components/feature{}/sub_{}/component_{}.tsx\n",
                    dir, dir, file
                ));
            }
        }
        let output = find_wrapper(&input);
        let savings = 100.0 - (count_tokens(&output) as f64 / count_tokens(&input) as f64 * 100.0);
        assert!(
            savings >= 40.0, // TODO: find pipe filter below 60% target — improve grouping
            "find filter: expected ≥40% savings, got {:.1}% (in={}, out={})",
            savings,
            count_tokens(&input),
            count_tokens(&output)
        );
    }

    #[test]
    fn test_auto_detect_mypy_output() {
        let input = "src/app.py:42: error: Argument 1 has incompatible type [arg-type]\n\
                     src/utils.py:10: error: Missing return statement [return]\n\
                     Found 2 errors in 2 files\n";
        let f = auto_detect_filter(input);
        let out = f(input);
        assert!(!out.is_empty());
    }

    #[test]
    fn test_parse_pipe_grep_line_unix_and_windows_paths() {
        assert_eq!(
            parse_pipe_grep_line("src/main.rs:42:fn main() {"),
            Some(("src/main.rs", "42", "fn main() {"))
        );
        assert_eq!(
            parse_pipe_grep_line(r"C:\proj\src\main.rs:42:fn main()"),
            Some((r"C:\proj\src\main.rs", "42", "fn main()"))
        );
        assert_eq!(
            parse_pipe_grep_line("D:/repo/lib.rs:7:let x: i32 = Foo::bar();"),
            Some(("D:/repo/lib.rs", "7", "let x: i32 = Foo::bar();"))
        );
        assert_eq!(
            parse_pipe_grep_line(r"e:\work\mod.rs:100:let url = 'http://localhost:8080';"),
            Some((
                r"e:\work\mod.rs",
                "100",
                "let url = 'http://localhost:8080';"
            ))
        );
        assert_eq!(parse_pipe_grep_line(r"C:\proj\src\main.rs"), None);
        assert_eq!(parse_pipe_grep_line(":42:missing_file"), None);
        assert_eq!(parse_pipe_grep_line(r"C:\:42:missing_filename"), None);
        assert_eq!(
            parse_pipe_grep_line("src/main.rs:not_a_num:fn main()"),
            None
        );
    }

    #[test]
    fn test_grep_wrapper_and_auto_detect_windows_paths() {
        let backslash_input = "C:\\proj\\src\\main.rs:42:fn main()\n\
                               C:\\proj\\src\\main.rs:50:    let x: usize = Foo::bar();\n";
        let f_back = auto_detect_filter(backslash_input);
        let out_back = f_back(backslash_input);
        assert!(out_back.contains("2 matches in 1F:"), "out={out_back}");
        assert!(
            out_back.contains(r"[file] C:\proj\src\main.rs (2):"),
            "out={out_back}"
        );
        assert!(out_back.contains("  42: fn main()"), "out={out_back}");
        assert!(
            out_back.contains("  50: let x: usize = Foo::bar();"),
            "out={out_back}"
        );

        let slash_input = "D:/repo/lib.rs:7:let x = 1;\n";
        let f_slash = auto_detect_filter(slash_input);
        let out_slash = f_slash(slash_input);
        assert!(out_slash.contains("1 matches in 1F:"), "out={out_slash}");
        assert!(
            out_slash.contains("[file] D:/repo/lib.rs (1):"),
            "out={out_slash}"
        );
        assert!(out_slash.contains("   7: let x = 1;"), "out={out_slash}");
    }

    #[test]
    fn test_grep_wrapper_mixed_windows_and_unix_paths() {
        let input = "C:\\proj\\src\\main.rs:42:fn main()\n\
                     D:/repo/lib.rs:7:let x = 1;\n\
                     src/unix.rs:19:pub fn run() {}\n";
        let f = auto_detect_filter(input);
        let out = f(input);
        assert!(out.contains("3 matches in 3F:"), "out={out}");
        assert!(
            out.contains(r"[file] C:\proj\src\main.rs (1):"),
            "out={out}"
        );
        assert!(out.contains("[file] D:/repo/lib.rs (1):"), "out={out}");
        assert!(out.contains("[file] src/unix.rs (1):"), "out={out}");
    }

    #[test]
    fn test_grep_wrapper_truncation_emits_tee_tail_hint() {
        let mut input = String::new();
        for line_num in 1..=15 {
            input.push_str(&format!(
                "src/cmds/system/pipe_cmd.rs:{line_num}:    let item_{line_num} = compute_value({line_num});\n"
            ));
        }

        // 1. Legacy file tee mode writes recovery file into RTK_TEE_DIR and emits tail -n +11 hint
        let tmp = crate::core::test_isolation::tempdir();
        let tee_dir = tmp.path().join("tee");
        crate::core::test_isolation::with_root(tmp.path(), || {
            let cfg_dir = crate::core::user_dirs::config().expect("test config dir");
            std::fs::create_dir_all(&cfg_dir).expect("create config dir");
            std::fs::write(cfg_dir.join("config.toml"), "[retriever]\nmode = \"tee\"\n")
                .expect("write config.toml");

            crate::core::user_env::with_path("RTK_TEE_DIR", Some(&tee_dir), || {
                let out = grep_wrapper(&input);
                assert!(
                    out.contains("  +5 [see remaining: tail -n +11 "),
                    "expected tee tail hint in output, got:\n{out}"
                );
                let logs: Vec<_> = std::fs::read_dir(&tee_dir)
                    .expect("tee dir created")
                    .filter_map(|e| e.ok())
                    .filter(|e| e.path().extension().is_some_and(|ext| ext == "log"))
                    .collect();
                assert_eq!(logs.len(), 1, "expected 1 tee log file");
                let saved = std::fs::read_to_string(logs[0].path()).expect("read tee log");
                assert_eq!(saved.lines().count(), 15);
                assert!(saved.contains("src/cmds/system/pipe_cmd.rs:15:"));
            });
        });

        // 2. Default sqlite recall mode emits recall hint
        let tmp_sqlite = crate::core::test_isolation::tempdir();
        crate::core::test_isolation::with_root(tmp_sqlite.path(), || {
            let out = grep_wrapper(&input);
            assert!(
                out.contains("  +5 [+5 hidden: rtk recall "),
                "expected recall hint in default mode, got:\n{out}"
            );
        });

        // 3. Disabled recovery falls back to bare +N count
        crate::core::user_env::with_vars(&[("RTK_RECALL", Some("0"))], || {
            let out = grep_wrapper(&input);
            assert!(
                out.contains("  +5\n"),
                "expected bare +5 when recovery is disabled, got:\n{out}"
            );
            assert!(!out.contains("[see remaining:") && !out.contains("rtk recall"));
        });
    }
}
