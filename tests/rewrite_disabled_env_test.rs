//! End-to-end check of `RTK_DISABLED=1` exported in the environment for
//! `rtk rewrite` (#1153): the exported form is a passthrough — exit 1 and
//! nothing on stdout — decided before any registry work, and only the exact
//! value `1` counts.

use std::process::Output;

mod common;

fn rtk_rewrite(cmd: &str, rtk_disabled: Option<&str>) -> std::io::Result<Output> {
    let mut rtk = common::rtk_command();
    rtk.args(["rewrite", cmd]);
    if let Some(value) = rtk_disabled {
        rtk.env("RTK_DISABLED", value);
    }
    rtk.output()
}

#[test]
fn rtk_disabled_in_env_is_a_passthrough() -> std::io::Result<()> {
    let out = rtk_rewrite("git status", Some("1"))?;

    assert_eq!(out.status.code(), Some(1), "passthrough exit code");
    assert!(out.stdout.is_empty(), "unexpected stdout: {:?}", out.stdout);
    Ok(())
}

/// Only the exact value `1` disables the rewrite, so a parent that exported
/// `RTK_DISABLED=1` can hand a child `RTK_DISABLED=0` to re-enable it.
#[test]
fn rtk_disabled_other_value_still_rewrites() -> std::io::Result<()> {
    for value in [None, Some("0"), Some(""), Some("true"), Some("01")] {
        let out = rtk_rewrite("git status", value)?;
        assert_eq!(out.status.code(), Some(3), "RTK_DISABLED={value:?}");
        assert_eq!(out.stdout, b"rtk git status", "RTK_DISABLED={value:?}");
    }
    Ok(())
}
