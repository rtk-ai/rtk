#![cfg(unix)]
//! Regression tests for #5192: BusyBox/non-GNU grep rejecting RTK's injected
//! parse flags on both file and piped stdin paths. The fake rejects what BusyBox
//! 1.36 rejects, `--null` and `--line-buffered`, and accepts `-I` as it does.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

mod common;

fn install_executable(path: &std::path::Path, script: &str) {
    std::fs::write(path, script).expect("write the wrapper script");
    let mut perms = std::fs::metadata(path)
        .expect("stat the wrapper script")
        .permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).expect("make the wrapper executable");
}

/// Hands every run that does not use a rejected flag to the host grep, found
/// on this process's own `PATH` and passed in `RTK_TEST_REAL_GREP`.
fn install_fake_busybox_grep(bin_dir: &std::path::Path) {
    let script = "#!/bin/sh\n\
                  for arg in \"$@\"; do\n\
                    case \"$arg\" in\n\
                      --line-buffered|--null)\n\
                        echo \"/bin/grep: unrecognized option: ${arg#--}\" >&2\n\
                        exit 2\n\
                        ;;\n\
                    esac\n\
                  done\n\
                  exec \"$RTK_TEST_REAL_GREP\" \"$@\"\n";
    install_executable(&bin_dir.join("grep"), script);
}

/// A grep that replays what GNU grep printed for one search and logs each run
/// to `$RTK_TEST_GREP_DIR/runs`, so a test can tell a single search from a
/// search followed by the verbatim rerun on any host, BusyBox included.
fn install_recorded_grep(bin_dir: &std::path::Path, stdout: &[u8], stderr: &str, exit: i32) {
    std::fs::write(bin_dir.join("stdout"), stdout).expect("write the recorded stdout");
    std::fs::write(bin_dir.join("stderr"), stderr).expect("write the recorded stderr");
    let script = format!(
        "#!/bin/sh\n\
         echo run >> \"$RTK_TEST_GREP_DIR/runs\"\n\
         cat \"$RTK_TEST_GREP_DIR/stdout\"\n\
         cat \"$RTK_TEST_GREP_DIR/stderr\" >&2\n\
         exit {exit}\n"
    );
    install_executable(&bin_dir.join("grep"), &script);
}

fn runs(bin_dir: &std::path::Path) -> usize {
    std::fs::read_to_string(bin_dir.join("runs")).map_or(0, |s| s.lines().count())
}

fn rtk_with_fake_grep(bin_dir: &std::path::Path) -> Command {
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let new_path = format!("{}:{orig_path}", bin_dir.display());
    let mut cmd = common::rtk_command();
    cmd.env("LC_ALL", "C")
        .env("PATH", new_path)
        .env("RTK_TEST_GREP_DIR", bin_dir);
    // Only the fake BusyBox grep hands over to the host grep; the recorded one does not.
    if let Some(real_grep) = which::which("grep")
        .ok()
        .and_then(|grep| std::path::absolute(grep).ok())
    {
        cmd.env("RTK_TEST_REAL_GREP", real_grep);
    }
    cmd
}

#[test]
fn busybox_grep_file_search_falls_back_to_passthrough() {
    let dir = tempfile::tempdir().unwrap();
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir(&bin_dir).unwrap();
    install_fake_busybox_grep(&bin_dir);

    let file = dir.path().join("a.txt");
    std::fs::write(&file, "hello world\nbye\n").unwrap();

    let out = rtk_with_fake_grep(&bin_dir)
        .args(["grep", "hello", file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "expected exit 0, got {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("hello world"), "stdout={stdout:?}");
}

#[test]
fn busybox_grep_piped_stdin_falls_back_to_passthrough() {
    let dir = tempfile::tempdir().unwrap();
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir(&bin_dir).unwrap();
    install_fake_busybox_grep(&bin_dir);

    let mut child = rtk_with_fake_grep(&bin_dir)
        .args(["grep", "hello"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"hello from stdin\nother line\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "expected exit 0, got {:?}, stderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("hello from stdin"), "stdout={stdout:?}");
}

#[test]
fn busybox_grep_preserves_genuine_error_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir(&bin_dir).unwrap();
    install_fake_busybox_grep(&bin_dir);

    let file = dir.path().join("a.txt");
    let missing = dir.path().join("missing.txt");
    std::fs::write(&file, "hello\n").unwrap();

    let out = rtk_with_fake_grep(&bin_dir)
        .args([
            "grep",
            "hello",
            file.to_str().unwrap(),
            missing.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("missing.txt"), "stderr={stderr:?}");
}

/// A genuine error after a match keeps rtk's own output and is not searched
/// again, even when its message carries the unsupported-option wording: the
/// missing operand here is named `invalid option`. The recorded streams are GNU
/// grep 3.12's for `rtk grep hello a.txt 'invalid option'`. Carried over from
/// #5199 (`genuine_late_error_is_not_re_run`, by @helmipradita).
#[test]
fn genuine_late_error_is_not_re_run() {
    let dir = tempfile::tempdir().expect("create a temp dir");
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir(&bin_dir).expect("create the bin dir");
    install_recorded_grep(
        &bin_dir,
        b"a.txt\x001:hello world\n",
        "grep: invalid option: No such file or directory\n",
        2,
    );

    let out = rtk_with_fake_grep(&bin_dir)
        .current_dir(dir.path())
        .args(["grep", "hello", "a.txt", "invalid option"])
        .output()
        .expect("run rtk grep");

    assert_eq!(out.status.code(), Some(2), "the engine's exit code");
    assert!(String::from_utf8_lossy(&out.stdout).contains("hello world"));
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid option"));
    assert_eq!(runs(&bin_dir), 1, "the search must run once");
}

/// A genuine error with no match, and no unsupported-option wording, is not
/// searched again either (GNU grep 3.12's streams for
/// `rtk grep absent a.txt missing.txt`).
#[test]
fn genuine_error_without_match_is_not_re_run() {
    let dir = tempfile::tempdir().expect("create a temp dir");
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir(&bin_dir).expect("create the bin dir");
    install_recorded_grep(
        &bin_dir,
        b"",
        "grep: missing.txt: No such file or directory\n",
        2,
    );

    let out = rtk_with_fake_grep(&bin_dir)
        .current_dir(dir.path())
        .args(["grep", "absent", "a.txt", "missing.txt"])
        .output()
        .expect("run rtk grep");

    assert_eq!(out.status.code(), Some(2), "the engine's exit code");
    assert!(String::from_utf8_lossy(&out.stderr).contains("missing.txt"));
    assert_eq!(runs(&bin_dir), 1, "the search must run once");
}
