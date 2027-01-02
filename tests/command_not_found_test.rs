#![cfg(unix)]
//! A program rtk cannot start is reported the way a shell reports it: the
//! program's name on stderr, and 127 or 126 as the exit code.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

mod common;

fn run(path: &Path, args: &[&str]) -> (Option<i32>, String) {
    let output = common::rtk_command()
        .args(args)
        .env("PATH", path)
        .output()
        .expect("spawn rtk");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// One command per way rtk starts a program: direct spawn, streaming runner,
/// captured output, forwarded usage, bypass, the raw fallback and a TOML filter.
#[test]
fn a_missing_program_is_named_and_exits_127() {
    let dir = tempfile::tempdir().expect("create PATH directory");
    for args in [
        &["phpstan", "--version"][..],
        &["ruff", "check"],
        &["golangci-lint", "run"],
        &["go", "test", "--help"],
        &["bypass", "rtk-missing-program"],
        &["rtk-missing-program"],
        &["make", "all"],
    ] {
        let program = match args[0] {
            "bypass" => args[1],
            program => program,
        };
        let (code, stderr) = run(dir.path(), args);
        assert_eq!(code, Some(127), "{args:?}: {stderr}");
        assert!(
            stderr.ends_with(&format!("rtk: {program}: command not found\n")),
            "{args:?}: {stderr}"
        );
    }
}

/// `execvp` answers EACCES for a missing program when a `PATH` directory cannot
/// be searched, which used to be reported as "Permission denied".
#[test]
fn an_unreadable_path_directory_does_not_turn_missing_into_denied() {
    let dir = tempfile::tempdir().expect("create PATH directory");
    let closed = dir.path().join("closed");
    std::fs::create_dir(&closed).expect("create closed directory");
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000))
        .expect("close directory");

    let (code, stderr) = run(&closed, &["phpstan", "--version"]);

    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700))
        .expect("reopen directory");
    assert_eq!(code, Some(127), "{stderr}");
    assert!(
        stderr.ends_with("rtk: phpstan: command not found\n"),
        "{stderr}"
    );
}

#[test]
fn a_file_that_is_not_executable_exits_126() {
    let dir = tempfile::tempdir().expect("create directory");
    let script = dir.path().join("script.sh");
    std::fs::write(&script, "echo hi\n").expect("write script");
    let script = script.to_str().expect("UTF-8 path");

    for args in [&["bypass", script][..], &[script]] {
        let (code, stderr) = run(dir.path(), args);
        assert_eq!(code, Some(126), "{args:?}: {stderr}");
        assert!(
            stderr.ends_with(&format!("rtk: {script}: Permission denied\n")),
            "{args:?}: {stderr}"
        );
    }
}
