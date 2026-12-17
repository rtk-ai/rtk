//! Regression tests for #5193 Part 2: `rtk pipeline search` and
//! `rtk pipeline add github:...` preserve the primary HTTP/TLS error when the
//! `gh` fallback cannot run or fails, and `pipeline add` warns about unpinned
//! installs only when a fetch actually succeeds without a resolved commit SHA.

#![cfg(all(unix, feature = "engine"))]

mod common;

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Output;

fn install_fake_gh(dir: &Path, body: &str) {
    let path = dir.join("gh");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fake gh");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod fake gh");
}

fn run_rtk(args: &[&str], path: impl AsRef<OsStr>, cfg_dir: Option<&Path>) -> Output {
    let mut cmd = common::rtk_command();
    cmd.args(args)
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("PATH", path)
        .env("LC_ALL", "C");
    if let Some(dir) = cfg_dir {
        cmd.env("RTK_CONFIG_DIR", dir);
    }
    cmd.output().expect("run rtk")
}

fn assert_http_before_gh(stderr: &str, http_needle: &str) {
    assert!(
        matches!(
            (stderr.find(http_needle), stderr.find("gh fallback:")),
            (Some(http_pos), Some(gh_pos)) if http_pos < gh_pos
        ),
        "expected `{http_needle}` before `gh fallback:` in:\n{stderr}"
    );
}

#[test]
fn pipeline_search_preserves_http_error_when_gh_is_missing_or_fails() {
    let missing = run_rtk(&["pipeline", "search"], "", None);
    assert_eq!(missing.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.contains("GitHub search is unreachable")
            && stderr.contains("GET https://api.github.com/search/repositories")
            && (stderr.contains("io:") || stderr.to_ascii_lowercase().contains("refused")),
        "missing HTTP details:\n{stderr}"
    );
    assert!(
        !stderr.contains("run gh")
            && !stderr.contains("No such file or directory")
            && !stderr.contains("gh fallback"),
        "missing gh masked HTTP error:\n{stderr}"
    );

    let bin_dir = common::tempdir();
    install_fake_gh(
        bin_dir.path(),
        "printf 'To get started with GitHub CLI, please run:  gh auth login\\n' >&2\nexit 1",
    );
    let failed = run_rtk(&["pipeline", "search"], bin_dir.path(), None);
    assert_eq!(failed.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert_http_before_gh(&stderr, "GET https://api.github.com/search/repositories");
    assert!(
        stderr.contains("gh api failed:") && stderr.contains("gh auth login"),
        "missing gh diagnostic:\n{stderr}"
    );
}

#[test]
fn pipeline_add_preserves_transport_error_without_unpinned_or_repo_check_noise() {
    let missing = run_rtk(
        &["pipeline", "add", "github:owner/repo", "--force"],
        "",
        None,
    );
    assert_eq!(missing.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.contains("could not fetch pipeline.toml from github:owner/repo")
            && stderr
                .contains("GET https://raw.githubusercontent.com/owner/repo/HEAD/pipeline.toml")
            && (stderr.contains("io:") || stderr.to_ascii_lowercase().contains("refused")),
        "missing transport error details:\n{stderr}"
    );
    assert!(
        !stderr.contains("installing UNPINNED")
            && !stderr.contains("is this an rtk pipeline repo?")
            && !stderr.contains("run gh")
            && !stderr.contains("No such file or directory")
            && !stderr.contains("gh fallback"),
        "unexpected noise on missing gh:\n{stderr}"
    );

    let bin_dir = common::tempdir();
    install_fake_gh(
        bin_dir.path(),
        "printf 'To get started with GitHub CLI, please run:  gh auth login\\n' >&2\nexit 1",
    );
    let failed = run_rtk(
        &["pipeline", "add", "github:owner/repo", "--force"],
        bin_dir.path(),
        None,
    );
    assert_eq!(failed.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("could not fetch pipeline.toml from github:owner/repo"),
        "missing transport context:\n{stderr}"
    );
    assert_http_before_gh(
        &stderr,
        "GET https://raw.githubusercontent.com/owner/repo/HEAD/pipeline.toml",
    );
    assert!(
        stderr.contains("gh auth login"),
        "missing gh diagnostic:\n{stderr}"
    );
    assert!(
        !stderr.contains("installing UNPINNED")
            && !stderr.contains("is this an rtk pipeline repo?"),
        "unexpected noise on failing gh:\n{stderr}"
    );
}

#[test]
fn pipeline_add_warns_unpinned_only_when_fetch_succeeds_without_sha() {
    let bin_dir = common::tempdir();
    install_fake_gh(
        bin_dir.path(),
        concat!(
            "case \"$*\" in\n",
            "  *contents/pipeline.toml*)\n",
            "    printf '[pipeline]\\nname = \"unpinned-demo\"\\nextends = \"rtk:default\"\\n'\n",
            "    exit 0\n",
            "    ;;\n",
            "  *) exit 1 ;;\n",
            "esac",
        ),
    );

    let unpinned_cfg = common::tempdir();
    let unpinned = run_rtk(
        &["pipeline", "add", "github:owner/repo", "--force"],
        bin_dir.path(),
        Some(unpinned_cfg.path()),
    );
    let stderr = String::from_utf8_lossy(&unpinned.stderr);
    assert!(unpinned.status.success(), "expected exit 0:\n{stderr}");
    assert!(
        stderr.contains(
            "could not resolve a commit for github:owner/repo — installing UNPINNED from the default branch"
        ),
        "expected UNPINNED warning:\n{stderr}"
    );

    let pinned_cfg = common::tempdir();
    let pinned = run_rtk(
        &[
            "pipeline",
            "add",
            "github:owner/repo@0123456789abcdef0123456789abcdef01234567",
            "--force",
        ],
        bin_dir.path(),
        Some(pinned_cfg.path()),
    );
    let stderr = String::from_utf8_lossy(&pinned.stderr);
    assert!(pinned.status.success(), "expected exit 0:\n{stderr}");
    assert!(
        !stderr.contains("installing UNPINNED"),
        "pinned sha must not warn UNPINNED:\n{stderr}"
    );
}
