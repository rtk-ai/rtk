#![cfg(unix)]
//! Pins `rtk init -g --agent dsh`'s `-g` routing to `$DSH_HOME`: the mutation
//! that turns `run_dsh_mode(global, ctx)` into `run_dsh_mode(false, ctx)` (and
//! the matching change to `uninstall_dsh`) left every existing `dsh.rs` test
//! green, because those call the `*_at` helpers directly with an explicit
//! path and never exercise the `global` branch's own home resolution.

use std::path::Path;
use std::process::{Command, Stdio};

mod common;

/// Runs rtk with `home` as its home and `dsh_home` as `$DSH_HOME`, in `cwd`.
fn rtk(home: &Path, dsh_home: &Path, cwd: &Path) -> Command {
    let mut cmd = common::rtk_command();
    cmd.env("HOME", home)
        .env("DSH_HOME", dsh_home)
        .env("RTK_DB_PATH", home.join("rtk.db"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local").join("share"))
        .env("LC_ALL", "C")
        .current_dir(cwd)
        .stdin(Stdio::null());
    cmd
}

fn run(home: &Path, dsh_home: &Path, cwd: &Path, args: &[&str]) {
    let out = rtk(home, dsh_home, cwd).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "rtk {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn global_install_writes_dsh_home_agents_md_not_the_current_directory() {
    let home = tempfile::tempdir().unwrap();
    let dsh_home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();

    run(
        home.path(),
        dsh_home.path(),
        cwd.path(),
        &["init", "-g", "--agent", "dsh"],
    );

    assert!(
        dsh_home.path().join("AGENTS.md").exists(),
        "-g must write $DSH_HOME/AGENTS.md"
    );
    assert!(
        !cwd.path().join("AGENTS.md").exists(),
        "-g must not write AGENTS.md into the current directory"
    );

    let content = std::fs::read_to_string(dsh_home.path().join("AGENTS.md")).unwrap();
    assert!(
        content.contains("rtk"),
        "the installed block must mention rtk: {content}"
    );
}

#[test]
fn global_uninstall_removes_dsh_home_agents_md_not_the_current_directory() {
    let home = tempfile::tempdir().unwrap();
    let dsh_home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();

    run(
        home.path(),
        dsh_home.path(),
        cwd.path(),
        &["init", "-g", "--agent", "dsh"],
    );
    assert!(dsh_home.path().join("AGENTS.md").exists());

    run(
        home.path(),
        dsh_home.path(),
        cwd.path(),
        &["init", "-g", "--agent", "dsh", "--uninstall"],
    );

    let content = std::fs::read_to_string(dsh_home.path().join("AGENTS.md")).unwrap_or_default();
    assert!(
        !content.contains("rtk-instructions"),
        "-g --uninstall must remove the block from $DSH_HOME/AGENTS.md: {content}"
    );
    assert!(
        !cwd.path().join("AGENTS.md").exists(),
        "-g --uninstall must not touch the current directory"
    );
}
