#![cfg(unix)]
//! `rtk bgrep` runs the bgrep binary natively and compacts its ripgrep-compatible output.
//! These tests replace bgrep with a small stand-in on PATH, so they do not need bgrep installed.

use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;

mod common;

fn fake_bgrep(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).expect("create fake bin dir");
    let path = bin.join("bgrep");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fake bgrep");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod bgrep");
    path
}

#[test]
fn bgrep_runs_the_bgrep_binary_and_groups_matches() {
    let dir = tempfile::tempdir().expect("test setup");
    let marker = dir.path().join("called");
    fake_bgrep(
        dir.path(),
        &format!(
            "echo called >> {marker:?}\n\
             i=1\n\
             while [ \"$i\" -le 210 ]; do\n\
               printf 'a.txt\\000%s:needle line %s\\n' \"$i\" \"$i\"\n\
               i=$((i + 1))\n\
             done",
        ),
    );

    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).expect("create work dir");
    std::fs::write(work.join("a.txt"), "needle line\n").expect("write fixture");

    let inherited = std::env::var("PATH").unwrap_or_default();
    let output = common::rtk_command()
        .env(
            "PATH",
            format!("{}:{inherited}", dir.path().join("bin").display()),
        )
        .args(["bgrep", "needle", "."])
        .current_dir(&work)
        .stdin(Stdio::null())
        .output()
        .expect("run rtk bgrep");

    assert!(output.status.success(), "rtk bgrep failed: {output:?}");
    assert!(marker.exists(), "rtk did not run the bgrep binary");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("210 matches in 1 files:"),
        "expected compacted output, got: {stdout}"
    );
    assert!(
        stdout.contains("+185 more in a.txt"),
        "expected cap hint for hidden matches, got: {stdout}"
    );
}

#[test]
fn bgrep_passes_ripgrep_flags_to_bgrep() {
    let dir = tempfile::tempdir().expect("test setup");
    let args_file = dir.path().join("args");
    fake_bgrep(
        dir.path(),
        &format!(
            "printf '%s\\n' \"$@\" > {args_file:?}\n\
             printf 'a.txt\\0001:needle one\\n'",
        ),
    );

    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).expect("create work dir");
    std::fs::write(work.join("a.txt"), "needle one\n").expect("write fixture");

    let inherited = std::env::var("PATH").unwrap_or_default();
    let output = common::rtk_command()
        .env(
            "PATH",
            format!("{}:{inherited}", dir.path().join("bin").display()),
        )
        .args(["bgrep", "-i", "-g", "*.txt", "needle", "."])
        .current_dir(&work)
        .stdin(Stdio::null())
        .output()
        .expect("run rtk bgrep");

    assert!(output.status.success(), "rtk bgrep failed: {output:?}");
    let args = std::fs::read_to_string(&args_file).expect("read captured args");
    assert!(
        args.contains("--with-filename"),
        "rg parse flags missing: {args}"
    );
    assert!(args.contains("--null"), "rg parse flags missing: {args}");
    assert!(args.contains("-i"), "user flag -i missing: {args}");
    assert!(args.contains("-g"), "user flag -g missing: {args}");
    assert!(args.contains("*.txt"), "glob value missing: {args}");
    assert!(args.contains("needle"), "pattern missing: {args}");
}

#[test]
fn bgrep_help_runs_bgrep_verbatim() {
    let dir = tempfile::tempdir().expect("test setup");
    let marker = dir.path().join("called");
    fake_bgrep(
        dir.path(),
        &format!("echo called >> {marker:?}\necho 'bgrep stand-in help'"),
    );

    let inherited = std::env::var("PATH").unwrap_or_default();
    let output = common::rtk_command()
        .env(
            "PATH",
            format!("{}:{inherited}", dir.path().join("bin").display()),
        )
        .args(["bgrep", "--help"])
        .stdin(Stdio::null())
        .output()
        .expect("run rtk bgrep --help");

    assert!(
        output.status.success(),
        "rtk bgrep --help failed: {output:?}"
    );
    assert!(marker.exists(), "rtk did not run bgrep for help");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), "bgrep stand-in help");
}
