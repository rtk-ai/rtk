//! A command that clap does not know but a TOML filter handles is a dispatch,
//! not a parse failure: it must not show up in `rtk gain --failures` (#5499).

#![cfg(unix)]

use rusqlite::Connection;
use std::fs;
use std::os::unix::fs::PermissionsExt;

mod common;

/// Runs `rtk <args>` with an executable `tool` on PATH that prints one line,
/// and returns the `rtk_cmd` of every `commands` row and the `raw_command` of
/// every `parse_failures` row it wrote.
fn run(tool: &str, args: &[&str]) -> (Vec<String>, Vec<String>) {
    let work = common::tempdir();
    let stub = work.path().join(tool);
    fs::write(&stub, "#!/bin/sh\necho stub-output\n").expect("write stub");
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).expect("chmod stub");
    let db = work.path().join("history.db");
    let path = format!(
        "{}:{}",
        work.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = common::rtk_command()
        .args(args)
        .current_dir(work.path())
        .env("PATH", path)
        .env("RTK_DB_PATH", &db)
        .output()
        .expect("run rtk");
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("stub-output"),
        "{out:?}"
    );
    let conn = Connection::open(&db).expect("open history");
    let column = |sql: &str| -> Vec<String> {
        conn.prepare(sql)
            .expect("prepare")
            .query_map([], |r| r.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("read")
    };
    (
        column("SELECT rtk_cmd FROM commands"),
        column("SELECT raw_command FROM parse_failures"),
    )
}

#[test]
fn toml_dispatched_command_is_not_booked_as_a_parse_failure() {
    let (commands, failures) = run("ssh", &["ssh", "host", "ls"]);
    assert!(
        commands.iter().any(|c| c.starts_with("rtk:toml ssh")),
        "{commands:?}"
    );
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
fn raw_fallback_is_still_booked_as_a_parse_failure() {
    let (_, failures) = run("rtk-no-filter-probe", &["rtk-no-filter-probe", "x"]);
    assert_eq!(failures, ["rtk-no-filter-probe x"]);
}
