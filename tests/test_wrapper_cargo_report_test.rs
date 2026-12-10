//! Machine-readable libtest reports should survive the generic test wrapper.

#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;

#[test]
fn test_wrapper_keeps_libtest_report_and_child_status() {
    let fixture = common::tempdir();
    let cargo = fixture.path().join("cargo");
    fs::write(
        &cargo,
        "#!/bin/sh\nprintf '%s\\n' \"$TEST_REPORT\"\nprintf 'fixture diagnostic\\n' >&2\nexit 101\n",
    )
    .unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(std::iter::once(fixture.path().to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();

    for (args, report) in [
        (
            &[
                "+nightly",
                "test",
                "--",
                "-Zunstable-options",
                "--format",
                "json",
            ][..],
            "{\"type\":\"test\",\"event\":\"failed\",\"name\":\"fixture\"}",
        ),
        (
            &["test", "--", "--format=junit"][..],
            "<testsuite failures=\"1\"/>",
        ),
    ] {
        let output = common::rtk_command()
            .args(["test", "cargo"])
            .args(args)
            .env("PATH", &path)
            .env("RTK_DB_PATH", fixture.path().join("tracking.db"))
            .env("TEST_REPORT", report)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(101));
        assert_eq!(output.stdout, format!("{report}\n").as_bytes());
        assert_eq!(output.stderr, b"fixture diagnostic\n");
    }
}
