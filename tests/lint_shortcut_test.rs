#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Output;

fn lint(
    tool: &str,
    args: &[&str],
    expected: &[&str],
    stdout: &str,
    stderr: &str,
    code: i32,
) -> Output {
    let dir = common::tempdir();
    let bin = dir.path().join(tool);
    fs::write(
        &bin,
        r#"#!/bin/sh
for arg do printf '%s\n' "$arg"; done > "$ARGV"
printf '%s' "$OUT"
printf '%s' "$ERR" >&2
exit "$CODE"
"#,
    )
    .unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    let argv = dir.path().join("argv");
    let out = common::rtk_command()
        .args(["lint", tool])
        .args(args)
        .env("PATH", dir.path())
        .env("ARGV", &argv)
        .env("OUT", stdout)
        .env("ERR", stderr)
        .env("CODE", code.to_string())
        .output()
        .unwrap();
    assert_eq!(
        fs::read_to_string(argv)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    out
}

fn lint_ruff(stdout: &str, stderr: &str, code: i32, args: &[&str]) -> Output {
    lint(
        "ruff",
        args,
        &["check", "--output-format=json", "example.py"],
        stdout,
        stderr,
        code,
    )
}

#[test]
fn lint_ruff_forwards_startup_failures_without_a_clean_verdict() {
    let err = "ruff failed\n  Cause: Failed to parse pyproject.toml\n  Cause: TOML parse error at line 2, column 15\n";
    for stdout in ["", "[]\n", "[ ]\n"] {
        let out = lint_ruff(stdout, err, 2, &["check", "example.py"]);
        assert_eq!(out.stderr, err.as_bytes(), "{out:?}");
        assert_eq!(out.stdout, stdout.as_bytes());
    }
}

#[test]
fn lint_ruff_never_calls_a_failed_empty_report_clean() {
    for empty in ["[]\n", "[ ]\n"] {
        let out = lint_ruff(empty, "failed\n", 1, &["example.py"]);
        assert_eq!(out.stdout, empty.as_bytes());
        assert_eq!(out.stderr, b"failed\n");
    }
    let clean = lint_ruff("[]\n", "", 0, &["example.py"]);
    assert_eq!(clean.stdout, b"Ruff: No issues found\n");
}

#[test]
fn lint_ruff_keeps_real_findings_and_their_exit_status() {
    let findings = r#"[{"code":"F401","message":"unused import","filename":"example.py","location":{"row":1,"column":1},"fix":null}]"#;
    let repeated = format!("[{}]", [&findings[1..findings.len() - 1]; 8].join(","));
    let out = lint_ruff(&repeated, "", 1, &["example.py"]);
    let shown = String::from_utf8(out.stdout).unwrap();
    assert!(shown.contains("F401"), "{shown}");
    assert!(shown.len() < repeated.len(), "{shown}");
}

#[test]
fn lint_ruff_keeps_the_check_shortcut_and_explicit_formats() {
    let out = lint(
        "ruff",
        &["format", "--output-format=concise"],
        &["check", "format", "--output-format=concise"],
        "example.py:1:1: F401 unused\n",
        "",
        1,
    );
    assert_eq!(out.stdout, b"example.py:1:1: F401 unused\n");
}

#[test]
fn lint_preserves_other_python_linter_arguments_and_status() {
    lint(
        "pylint",
        &["--errors-only"],
        &["--output-format=json2", "--errors-only", "."],
        "{}",
        "",
        0,
    );
    lint(
        "pylint",
        &["--output-format=text", "file.py"],
        &["--output-format=json2", "file.py"],
        "{}",
        "",
        0,
    );
    lint(
        "mypy",
        &["--strict", "file.py"],
        &["--strict", "file.py"],
        "",
        "",
        0,
    );
    let failed = lint(
        "flake8",
        &["--quiet"],
        &["--quiet"],
        "",
        "fixture diagnostic\n",
        137,
    );
    assert!(String::from_utf8_lossy(&failed.stderr).contains("stderr: fixture diagnostic"));
    let out = lint("flake8", &[], &[], "failed\n", "", 128);
    assert!(out.stderr.is_empty());
}
