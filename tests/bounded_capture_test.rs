#![cfg(unix)]
mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Output;

const CAP: usize = 10 * 1024 * 1024;

fn via_lint(stdout: &[u8], stderr: &[u8], code: i32) -> Output {
    via("eslint", &["lint", "eslint", "."], stdout, stderr, code)
}

fn via(tool: &str, args: &[&str], stdout: &[u8], stderr: &[u8], code: i32) -> Output {
    let dir = common::tempdir();
    let root = dir.path();
    let db = root.join("history.db");
    let tool = root.join(tool);
    fs::write(
        &tool,
        r#"#!/bin/sh
printf x >> runs
/bin/cat err >&2 &
writer=$!
/bin/cat out
wait "$writer"
exit "$CODE"
"#,
    )
    .unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(root.join("out"), stdout).unwrap();
    fs::write(root.join("err"), stderr).unwrap();
    let result = common::rtk_command()
        .current_dir(root)
        .args(args)
        .env("PATH", root)
        .env("RTK_DB_PATH", &db)
        .env("CODE", code.to_string())
        .output()
        .unwrap();
    assert_eq!(fs::read(root.join("runs")).unwrap(), b"x");
    assert_eq!(result.status.code(), Some(code));
    if stdout.len() > CAP || stderr.len() > CAP {
        let conn = rusqlite::Connection::open(db).unwrap();
        let rows: i64 = conn.query_row(
            "SELECT count(*) FROM commands WHERE rtk_cmd LIKE 'rtk:passthrough %' AND input_tokens=0 AND output_tokens=0",
            [],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(rows, 1);
    }
    result
}

fn exact(actual: &[u8], expected: &[u8]) {
    assert_eq!(actual.len(), expected.len());
    assert!(actual == expected);
}

#[test]
fn an_oversize_single_json_line_is_forwarded_without_filtering() {
    let mut stdout = vec![b' '; CAP + 1];
    stdout[0] = b'[';
    stdout[CAP] = b']';
    let stderr = b"a diagnostic\r\nno final newline";
    let out = via_lint(&stdout, stderr, 2);
    exact(&out.stdout, &stdout);
    exact(&out.stderr, stderr);
}

#[test]
fn an_oversize_stderr_also_forwards_a_small_stdout() {
    let stderr = vec![b'e'; CAP + 1];
    let stdout = b"[]";
    let out = via_lint(stdout, &stderr, 0);
    exact(&out.stdout, stdout);
    exact(&out.stderr, &stderr);
}

#[test]
fn simultaneously_full_pipes_preserve_raw_bytes_and_status() {
    let mut stdout = vec![b'x'; CAP + 65537];
    stdout.extend_from_slice(b"\xffout-tail");
    let mut stderr = vec![b'y'; CAP + 12345];
    stderr.extend_from_slice(b"\x80err-tail");
    let out = via_lint(&stdout, &stderr, 17);
    exact(&out.stdout, &stdout);
    exact(&out.stderr, &stderr);
}

#[test]
fn json_at_the_exact_limit_still_uses_the_filter() {
    let mut stdout = vec![b' '; CAP];
    stdout[0] = b'[';
    stdout[CAP - 1] = b']';
    let out = via_lint(&stdout, b"", 0);
    assert!(out.stdout.len() < 100);
    assert!(String::from_utf8(out.stdout).unwrap().contains("No issues"));
    assert!(out.stderr.is_empty());
}

#[test]
fn runner_keeps_oversize_ruff_output_even_without_newlines() {
    let stdout = vec![b'!'; CAP + 1];
    let stderr = b"tool failed\r\n";
    let out = via("ruff", &["ruff", "check", "."], &stdout, stderr, 2);
    exact(&out.stdout, &stdout);
    exact(&out.stderr, stderr);
}

fn git_with_large_probe(args: &[&str]) -> Output {
    let dir = common::tempdir();
    let root = dir.path();
    let tool = root.join("git");
    fs::write(
        &tool,
        r#"#!/bin/sh
case "$*" in
    *log*|*diff*) printf 'probe-only'; /bin/cat probe ;;
    *add*) printf x >> applied ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    fs::File::create(root.join("probe"))
        .unwrap()
        .set_len(CAP as u64)
        .unwrap();
    let result = common::rtk_command()
        .current_dir(root)
        .arg("git")
        .args(args)
        .env("PATH", root)
        .output()
        .unwrap();
    if args[0] == "add" {
        assert_eq!(fs::read(root.join("applied")).unwrap(), b"x");
    }
    result
}

#[test]
fn git_log_does_not_forward_private_commit_markers() {
    for args in [&["log"][..], &["log", "-1"], &["log", "--oneline"]] {
        let result = git_with_large_probe(args);
        assert!(!result.status.success(), "{args:?}");
        assert!(result.stdout.is_empty());
        assert!(String::from_utf8_lossy(&result.stderr).contains("per-stream limit"));
    }
}

#[test]
fn git_add_keeps_success_when_the_optional_stat_overflows() {
    let result = git_with_large_probe(&["add", "."]);
    assert!(result.status.success());
    assert!(result.stdout.is_empty());
    assert!(result.stderr.is_empty());
}

#[test]
fn user_selected_git_log_format_and_count_are_safe_to_forward() {
    let result = git_with_large_probe(&["log", "-1", "--oneline"]);
    assert!(result.status.success());
    assert!(result.stdout.starts_with(b"probe-only"));
    assert_eq!(result.stdout.len(), CAP + b"probe-only".len());
    assert!(result.stderr.is_empty());
}

#[test]
fn runner_preserves_its_small_output_line_conventions() {
    let out = via("ruff", &["ruff", "check", "."], b"", b"first\r\nsecond", 2);
    exact(&out.stderr, b"first\nsecond\n");
    assert!(out.stdout.is_empty());
    let out = via("ruff", &["ruff", "check", "."], b"[]\n", b"warning\n", 0);
    exact(&out.stderr, b"warning\n");
}

#[test]
fn runner_passes_a_failed_command_through_before_filtering() {
    let raw = b"fixture\n2 directories, 4 files\n";
    let out = via("tree", &["tree"], raw, b"cannot read directory\n", 1);
    exact(&out.stdout, raw);
    exact(&out.stderr, b"cannot read directory\n");
    let ok = via("tree", &["tree"], raw, b"", 0);
    exact(&ok.stdout, b"fixture\n");
    assert!(ok.stderr.is_empty());
}
#[test]
fn combined_filter_does_not_print_stderr_twice() {
    let out = via(
        "docker",
        &["docker", "logs", "fixture"],
        b"start\n",
        b"diagnostic\n",
        0,
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(text.matches("diagnostic").count(), 1);
    assert!(out.stderr.is_empty());
}
