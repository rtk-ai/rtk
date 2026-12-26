#![cfg(windows)]
//! Windows-only end-to-end coverage.
//!
//! Much of `tests/` is gated `#![cfg(unix)]`. These are smoke tests, not
//! exhaustive ones: they pin the behaviours that are genuinely different on
//! Windows — CRLF line endings, backslash paths, paths containing spaces, and
//! which shell `rtk summary` hands a command to.

mod common;

use std::io::Write;
use std::process::{Command, Output, Stdio};

fn stdout_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn run_with_stdin(command: &mut Command, input: &[u8]) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rtk");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(input)
        .expect("write stdin");
    child.wait_with_output().expect("wait for rtk")
}

// --- basic binary health -------------------------------------------------

#[test]
fn version_runs_on_windows() {
    let out = common::rtk_command().arg("--version").output().unwrap();
    assert!(out.status.success(), "rtk --version failed");
    assert!(
        stdout_of(&out).contains(env!("CARGO_PKG_VERSION")),
        "version output missing crate version: {}",
        stdout_of(&out)
    );
}

// --- CRLF handling -------------------------------------------------------

#[test]
fn wc_counts_crlf_lines_from_stdin() {
    let out = run_with_stdin(
        common::rtk_command().args(["wc", "-l"]),
        b"alpha\r\nbeta\r\n",
    );
    assert!(out.status.success(), "rtk wc -l failed");
    assert_eq!(stdout_of(&out).trim(), "2");
}

#[test]
fn read_does_not_drop_crlf_content() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("crlf.txt");
    std::fs::write(&file, "first\r\nsecond\r\nthird\r\n").unwrap();

    let out = common::rtk_command()
        .args(["read", file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success(), "rtk read failed");

    let text = stdout_of(&out);
    for expected in ["first", "second", "third"] {
        assert!(text.contains(expected), "missing {expected} in:\n{text}");
    }
}

// --- Windows paths -------------------------------------------------------

#[test]
fn ls_handles_backslash_path_with_spaces() {
    let dir = tempfile::tempdir().unwrap();
    let spaced = dir.path().join("Program Files Test");
    std::fs::create_dir(&spaced).unwrap();
    std::fs::write(spaced.join("alpha.txt"), "a").unwrap();
    std::fs::write(spaced.join("beta.txt"), "b").unwrap();

    let arg = spaced.to_str().unwrap();
    assert!(arg.contains('\\'), "temp path was not a backslash path");

    let out = common::rtk_command().args(["ls", arg]).output().unwrap();
    assert!(out.status.success(), "rtk ls failed on {arg}");

    let text = stdout_of(&out);
    assert!(text.contains("alpha.txt"), "alpha.txt missing in:\n{text}");
    assert!(text.contains("beta.txt"), "beta.txt missing in:\n{text}");
}

// --- shell selection (see src/core/shell.rs) -----------------------------

#[test]
fn summary_runs_cmd_builtins() {
    let out = common::rtk_command()
        .args(["summary", "echo RTK_CMD_OK"])
        .output()
        .unwrap();
    assert!(out.status.success(), "rtk summary of a cmd builtin failed");
    assert!(
        stdout_of(&out).contains("RTK_CMD_OK"),
        "cmd builtin output missing:\n{}",
        stdout_of(&out)
    );
}

// --- hooks ---------------------------------------------------------------

#[test]
fn init_show_reports_configuration_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let out = common::rtk_command()
        .current_dir(dir.path())
        .args(["init", "--show"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "rtk init --show failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !dir.path().join("CLAUDE.md").exists(),
        "init --show must not write CLAUDE.md"
    );
}
