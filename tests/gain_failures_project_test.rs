//! Integration tests: `rtk gain --failures --project` CLI wiring.
//!
//! Unit tests in `analytics::gain` exercise `render_failures` directly, but
//! `gain::run` must also forward `project_scope` into `show_failures`.

use std::path::Path;
use tempfile::TempDir;

mod common;

fn isolating_env(home: &Path) -> Vec<(String, std::ffi::OsString)> {
    vec![
        ("HOME".into(), home.as_os_str().to_owned()),
        ("RTK_DB_PATH".into(), home.join("rtk.db").into_os_string()),
        (
            "XDG_CONFIG_HOME".into(),
            home.join(".config").into_os_string(),
        ),
        (
            "XDG_DATA_HOME".into(),
            home.join(".local").join("share").into_os_string(),
        ),
    ]
}

fn run_rtk(args: &[&str], cwd: &Path, home: &Path) -> std::process::Output {
    let mut cmd = common::rtk_command();
    cmd.args(args)
        .current_dir(cwd)
        .envs(isolating_env(home))
        .env("LC_ALL", "C");
    cmd.output().expect("spawn rtk")
}

#[test]
fn test_gain_failures_project_cli_scoping() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let proj_a = tmp.path().join("proj_a");
    let proj_a_sub = proj_a.join("sub");
    let proj_b_sub = tmp.path().join("proj_b").join("sub");
    let empty_dir = tmp.path().join("empty");
    for dir in [&home, &proj_a, &proj_a_sub, &proj_b_sub, &empty_dir] {
        std::fs::create_dir_all(dir).expect("create test dir");
    }

    // Record one parse failure in each directory through the CLI binary.
    for (dir, cmd_name) in [
        (&proj_a, "nonexistent_cmd_a"),
        (&proj_a_sub, "nonexistent_cmd_a_sub"),
        (&proj_b_sub, "nonexistent_cmd_b_sub"),
    ] {
        let out = run_rtk(&[cmd_name], dir, &home);
        assert!(
            !out.status.success(),
            "missing binary {cmd_name} should exit nonzero"
        );
    }

    // Unscoped view lists all three projects with distinct full-path labels.
    let unscoped = run_rtk(&["gain", "--failures"], &proj_a, &home);
    assert!(unscoped.status.success());
    let unscoped_out = String::from_utf8_lossy(&unscoped.stdout);
    assert!(
        unscoped_out.contains("RTK Parse Failures\n"),
        "expected unscoped title: {unscoped_out}"
    );
    assert!(
        !unscoped_out.contains("Scope:"),
        "unscoped view must not print Scope: {unscoped_out}"
    );
    assert!(unscoped_out.contains("nonexistent_cmd_a"));
    assert!(unscoped_out.contains("nonexistent_cmd_a_sub"));
    assert!(unscoped_out.contains("nonexistent_cmd_b_sub"));

    // Scoped view from proj_a includes proj_a and proj_a/sub, excludes proj_b/sub.
    let scoped = run_rtk(&["gain", "--failures", "--project"], &proj_a, &home);
    assert!(scoped.status.success());
    let scoped_out = String::from_utf8_lossy(&scoped.stdout);
    assert!(
        scoped_out.contains("RTK Parse Failures (Project Scope)"),
        "expected scoped title: {scoped_out}"
    );
    assert!(
        scoped_out.contains("Scope:"),
        "expected Scope line: {scoped_out}"
    );
    assert!(
        !scoped_out.contains("nonexistent_cmd_b_sub"),
        "sibling project must be excluded: {scoped_out}"
    );
    let sub_line = scoped_out
        .lines()
        .find(|l| l.contains("[FAIL]") && l.contains("nonexistent_cmd_a_sub"))
        .expect("subdir row present");
    assert!(
        sub_line.contains("(sub)"),
        "subdir row must carry (sub) label: {sub_line}"
    );
    let root_line = scoped_out
        .lines()
        .find(|l| {
            l.contains("[FAIL]")
                && l.contains("nonexistent_cmd_a")
                && !l.contains("nonexistent_cmd_a_sub")
        })
        .expect("root row present");
    assert!(
        !root_line.contains('('),
        "scope root row must not carry a label: {root_line}"
    );

    // Scoped view from a directory with no failures prints the scoped empty message.
    let empty = run_rtk(&["gain", "--failures", "--project"], &empty_dir, &home);
    assert!(empty.status.success());
    assert_eq!(
        String::from_utf8_lossy(&empty.stdout),
        "No parse failures recorded for this project.\n"
    );
}
