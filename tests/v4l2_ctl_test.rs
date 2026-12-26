#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::process::Output;

// First four resolutions of each format from a Logitech C920 with v4l2-ctl 1.32.0.
const RAW_FORMATS: &str = include_str!("fixtures/v4l2_ctl_c920_formats_raw.txt");

fn run_v4l2_ctl(args: &[&str]) -> Output {
    let dir = common::tempdir();
    let tool = dir.path().join("v4l2-ctl");
    let formats = dir.path().join("formats.txt");
    std::fs::write(&formats, RAW_FORMATS).expect("write webcam fixture");
    std::fs::write(
        &tool,
        "#!/bin/sh\n\
         if [ \"$*\" = '-d /dev/missing --list-formats-ext' ]; then\n\
           printf 'Cannot open device /dev/missing, exiting.\\n' >&2\n\
           exit 1\n\
         fi\n\
         /bin/cat \"$V4L2_FORMATS_FIXTURE\"\n",
    )
    .expect("write v4l2-ctl stub");
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755))
        .expect("make stub executable");

    common::rtk_command()
        .env("V4L2_FORMATS_FIXTURE", formats)
        .arg(tool)
        .args(args)
        .output()
        .expect("run rtk v4l2-ctl")
}

#[test]
fn format_listing_compacts_captured_rows() {
    let expected = RAW_FORMATS.replace("Discrete ", "");
    for args in [
        &["--list-formats-ext"][..],
        &["--list-formats-ext", "--device=1"],
    ] {
        let out = run_v4l2_ctl(args);
        assert!(out.status.success());
        assert!(out.stderr.is_empty());
        let filtered = String::from_utf8_lossy(&out.stdout);
        assert_eq!(filtered, expected, "{args:?}");
        assert!(filtered.len() * 5 <= RAW_FORMATS.len() * 4);
        assert!(
            filtered.split_whitespace().count() * 5 <= RAW_FORMATS.split_whitespace().count() * 4
        );
    }
}

#[test]
fn other_invocations_pass_through() {
    for args in [
        &["--list-devices"][..],
        &["--list-formats-ext", "--verbose"],
    ] {
        let out = run_v4l2_ctl(args);
        assert!(out.status.success());
        assert_eq!(out.stdout, RAW_FORMATS.as_bytes());
        assert!(out.stderr.is_empty());
    }
}

#[test]
fn missing_device_keeps_stderr_and_exit_code() {
    let out = run_v4l2_ctl(&["-d", "/dev/missing", "--list-formats-ext"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(out.stderr, b"Cannot open device /dev/missing, exiting.\n");
}

#[test]
fn toml_opt_out_skips_the_rewrite() {
    let out = common::rtk_command()
        .env("RTK_NO_TOML", "1")
        .args(["rewrite", "v4l2-ctl --list-formats-ext"])
        .output()
        .expect("run rtk rewrite");
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(out.stderr.is_empty());
}
