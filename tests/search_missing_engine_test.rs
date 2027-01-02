#![cfg(unix)]
//! A missing engine exits 127 with a clear message; ripgrep-only flags given to grep
//! get a one-line pointer to `rtk rg`; grep never silently becomes rg.

use std::process::Command;

mod common;

fn rtk() -> Command {
    let mut cmd = common::rtk_command();
    cmd.env("LC_ALL", "C");
    cmd
}

fn on_path(bin: &str) -> bool {
    Command::new(bin)
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn tree() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join(".hid")).unwrap();
    std::fs::create_dir_all(dir.path().join("sub")).unwrap();
    std::fs::write(dir.path().join(".hid/h.txt"), "needle hidden\n").unwrap();
    std::fs::write(dir.path().join("sub/a.txt"), "needle visible\n").unwrap();
    dir
}

#[test]
fn missing_engine_exits_127_naming_it() {
    let empty = tempfile::tempdir().unwrap();
    for args in [["grep", "needle", "."], ["rg", "needle", "."]] {
        let out = rtk()
            .env("PATH", empty.path())
            .args(args)
            .output()
            .expect("run rtk");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(127), "{args:?}: {stderr}");
        assert!(
            stderr.contains(args[0]) && stderr.contains("not in PATH"),
            "{stderr}"
        );
        assert!(!stderr.contains("os error"), "{stderr}");
    }
}

#[test]
fn grep_with_glob_exits_2_and_points_to_rtk_rg() {
    if !on_path("grep") {
        eprintln!("skipping: grep is required");
        return;
    }
    let dir = tree();
    let out = rtk()
        .current_dir(dir.path())
        .args(["grep", "--glob", "*.txt", "-rn", "needle", "."])
        .output()
        .expect("run rtk");
    let stderr = String::from_utf8_lossy(&out.stderr);
    // No real grep accepts --glob.
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("rtk: --glob is a ripgrep option"),
        "{stderr}"
    );
    assert!(stderr.contains("rtk rg"), "{stderr}");
}

#[test]
fn recursive_grep_still_searches_hidden_dirs() {
    if !on_path("grep") {
        eprintln!("skipping: grep is required");
        return;
    }
    let dir = tree();
    let out = rtk()
        .current_dir(dir.path())
        .args(["grep", "-rn", "needle", "."])
        .output()
        .expect("run rtk");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        stdout.contains("h.txt"),
        "grep must not become rg: {stdout}"
    );
}
