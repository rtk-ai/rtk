//! CLI checks against a stand-in for DDEV's project-local Drush runner.

#![cfg(unix)]

mod common;

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::process::Output;

// Default table layout from the Drupal 9.4.8 module list at
// https://www.drupal.org/forum/support/post-installation/2022-11-10/node-revisions-list-only-shows-current-revision,
// with an unversioned local extension to cover empty cells.
const DRUSH_TABLE: &str = include_str!("fixtures/drush_pm_list.txt");
const COMPACT_TABLE: &str = concat!(
    " Package\t\tName\t\t\t\t\t\tStatus\t   Version\n",
    " Core\t\t\tActions (action)\t\t\t\tEnabled\t   9.4.8\n",
    " Core\t\t\tAutomated Cron (automated_cron)\t\t\tEnabled\t   9.4.8\n",
    " Web services\t\tHTTP Basic Authentication (basic_auth)\t\tEnabled\t   9.4.8\n",
    " Other\t\t\tCKEditor 4 (contrib) (ckeditor)\t\t\tEnabled\t   1.0.1\n",
    "\t\t\tLocal  Tools (local_tools)\t\t\tEnabled\n",
);

fn run_ddev(args: &[impl AsRef<OsStr>], stdout: &str, code: i32) -> Output {
    let dir = common::tempdir();
    let stub = dir.path().join("ddev");
    fs::write(
        &stub,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > argv\ncat stdout\nprintf 'DDEV diagnostic\\n' >&2\nexit \"$DDEV_TEST_EXIT\"\n",
    )
    .expect("write DDEV stub");
    fs::set_permissions(stub, fs::Permissions::from_mode(0o755))
        .expect("make DDEV stub executable");
    fs::write(dir.path().join("stdout"), stdout).expect("write child stdout");

    let path = std::iter::once(dir.path().to_path_buf())
        .chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ))
        .collect::<Vec<_>>();
    let output = common::rtk_command()
        .env("PATH", std::env::join_paths(path).expect("join test PATH"))
        .env("DDEV_TEST_EXIT", code.to_string())
        .current_dir(dir.path())
        .arg("ddev")
        .args(args)
        .output()
        .expect("run rtk ddev");

    let argv = fs::read(dir.path().join("argv")).expect("read DDEV argv");
    let expected = args
        .iter()
        .flat_map(|arg| {
            arg.as_ref()
                .as_bytes()
                .iter()
                .copied()
                .chain(std::iter::once(b'\n'))
        })
        .collect::<Vec<_>>();
    assert_eq!(argv, expected);
    assert_eq!(output.status.code(), Some(code));
    assert_eq!(output.stderr, b"DDEV diagnostic\n");
    output
}

#[test]
fn preserves_non_utf8_arguments() {
    let args = [
        OsStr::new("drush"),
        OsStr::new("pml"),
        OsStr::from_bytes(b"--uri=/tmp/\xff"),
    ];
    assert_eq!(
        run_ddev(&args, DRUSH_TABLE, 0).stdout,
        DRUSH_TABLE.as_bytes()
    );
}

#[cfg(feature = "engine")]
#[test]
fn leaves_nested_command_to_ddev_when_an_rtk_task_uses_its_name() {
    let config = common::tempdir();
    fs::write(
        config.path().join("pipeline.toml"),
        "[pipeline]\nname = \"example\"\n[task.ddev]\nkind = \"digest\"\n",
    )
    .expect("write pipeline config");

    let output = common::rtk_command()
        .env("RTK_CONFIG_DIR", config.path())
        .args(["rewrite", "--", "ddev drush pml --status=enabled"])
        .output()
        .expect("run rtk rewrite");
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
}

#[test]
fn compacts_default_module_list() {
    let cases: &[&[&str]] = &[
        &["drush", "pml", "--status=enabled"],
        &["drush", "pm:list", "--status", "enabled"],
        &["drush", "pm-list", "--package", "Web services"],
    ];
    for args in cases {
        let output = run_ddev(args, DRUSH_TABLE, 0);
        assert_eq!(output.stdout, COMPACT_TABLE.as_bytes());
        assert!(
            rtk_text::estimate_tokens(COMPACT_TABLE) * 5
                <= rtk_text::estimate_tokens(DRUSH_TABLE) * 4
        );
    }
}

#[test]
fn preserves_explicit_output_and_other_ddev_commands() {
    let cases: &[(&[&str], &str)] = &[
        (
            &["drush", "pml", "--format=json"],
            "{\"node\":{\"status\":\"Enabled\"}}",
        ),
        (
            &["drush", "pml", "--format", "yaml"],
            "node:\n  status: Enabled\n",
        ),
        (&["drush", "pml", "--format", "table"], DRUSH_TABLE),
        (
            &[
                "drush",
                "pml",
                "--fields=package,display_name,status,version",
            ],
            DRUSH_TABLE,
        ),
        (
            &[
                "drush",
                "pml",
                "--fields",
                "package,display_name,status,version",
            ],
            DRUSH_TABLE,
        ),
        (&["drush", "pml", "--verbose"], DRUSH_TABLE),
        (&["drush", "pml", "--", "--status=enabled"], DRUSH_TABLE),
        (&["drush", "@local", "pml"], DRUSH_TABLE),
        (&["drush", "status"], DRUSH_TABLE),
        (&["describe", "--json-output"], "{\"name\":\"example\"}"),
    ];
    for (args, raw) in cases {
        assert_eq!(run_ddev(args, raw, 0).stdout, raw.as_bytes(), "{args:?}");
    }
}

#[test]
fn preserves_unrecognized_output_and_failures() {
    let args = ["drush", "pml", "--status", "enabled"];
    let unfamiliar =
        "| Package | Name | Status | Version |\n| Core | Node (node) | Enabled | 9.4.8 |";
    assert_eq!(run_ddev(&args, unfamiliar, 0).stdout, unfamiliar.as_bytes());
    let wrapped = DRUSH_TABLE.replace("Enabled    9.4.8\n", "Enabled    9.4.8\n (continued)\n");
    assert_eq!(run_ddev(&args, &wrapped, 0).stdout, wrapped.as_bytes());
    let non_ascii = DRUSH_TABLE.replace("Actions", "Sökning");
    assert_eq!(run_ddev(&args, &non_ascii, 0).stdout, non_ascii.as_bytes());
    assert_eq!(
        run_ddev(&args, DRUSH_TABLE, 17).stdout,
        DRUSH_TABLE.as_bytes()
    );
    assert_eq!(run_ddev(&args, " \r\n", 17).stdout, b" \r\n");
}

#[test]
fn rewrites_only_ddev_drush_module_lists() {
    let rewrite = |command| {
        common::rtk_command()
            .args(["rewrite", "--", command])
            .output()
            .expect("run rtk rewrite")
            .stdout
    };
    assert_eq!(
        rewrite("ddev drush pml --status=enabled 2>&1"),
        b"rtk ddev drush pml --status=enabled 2>&1"
    );
    for command in [
        "ddev drush status",
        "ddev drush pm:list-extra",
        "ddev describe",
    ] {
        assert!(rewrite(command).is_empty(), "{command}");
    }
    assert!(!rewrite("ddev drush pml | grep Enabled").starts_with(b"rtk ddev"));
}
