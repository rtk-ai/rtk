//! A failed `pnpm install` / `pnpm list` must not lose the reason when pnpm
//! (or a wrapper around it) reports it on stdout only. See #2023, #4858.
//! The fake-pnpm approach comes from #2593.
#![cfg(unix)]

mod common;

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Output;

/// Write a fake `pnpm` that runs `body` as a shell script.
fn fake_pnpm(dir: &Path, body: &str) {
    let path = dir.join("pnpm");
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write fake pnpm");
    let mut permissions = fs::metadata(&path).expect("metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&path, permissions).expect("chmod fake pnpm");
}

fn run_rtk(dir: &Path, args: &[&str]) -> Output {
    rtk_with_pnpm(dir, args).output().expect("run rtk")
}

fn rtk_with_pnpm(dir: &Path, args: &[&str]) -> std::process::Command {
    let current = env::var_os("PATH").unwrap_or_default();
    let path =
        env::join_paths(std::iter::once(dir.to_path_buf()).chain(env::split_paths(&current)))
            .expect("join PATH");
    // rtk_command() keeps the child's tracking data off the real ~/.local/share/rtk.
    let mut cmd = common::rtk_command();
    cmd.args(args).env("PATH", path);
    cmd
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn install_failure_on_stdout_is_shown_filtered() {
    let temp = tempfile::tempdir().expect("tempdir");
    fake_pnpm(
        temp.path(),
        "echo 'Progress: resolved 12, reused 0, downloaded 3, added 0'\n\
         echo 'ERR_PNPM_FETCH_404 GET https://registry.npmjs.org/@missing/pkg: Not Found - 404'\n\
         exit 1",
    );

    let output = run_rtk(temp.path(), &["pnpm", "install"]);
    let stdout = text(&output.stdout);

    assert_eq!(output.status.code(), Some(1), "exit code must propagate");
    assert!(stdout.contains("ERR_PNPM_FETCH_404"), "got: {stdout:?}");
    assert!(
        !stdout.contains("Progress:"),
        "progress must be filtered, got: {stdout:?}"
    );
}

#[test]
fn install_failure_without_error_keyword_is_not_reported_as_ok() {
    // A policy gate in front of pnpm: refusal on stdout, no "ERR"/"error" word,
    // so filter_pnpm_install keeps nothing and would print "ok".
    let temp = tempfile::tempdir().expect("tempdir");
    fake_pnpm(
        temp.path(),
        "echo 'BLOCKED by policy: lockfile changes need review'\nexit 3",
    );

    let output = run_rtk(temp.path(), &["pnpm", "install"]);
    let stdout = text(&output.stdout);

    assert_eq!(output.status.code(), Some(3), "exit code must propagate");
    assert!(stdout.contains("BLOCKED by policy"), "got: {stdout:?}");
    assert_ne!(stdout.trim(), "ok", "a failure must never read as ok");
}

#[test]
fn install_failure_with_stderr_keeps_stderr_only() {
    let temp = tempfile::tempdir().expect("tempdir");
    fake_pnpm(
        temp.path(),
        "echo 'Progress: resolved 1'\necho 'ERR_PNPM_NO_LOCKFILE missing lockfile' >&2\nexit 1",
    );

    let output = run_rtk(temp.path(), &["pnpm", "install"]);
    let stdout = text(&output.stdout);
    let stderr = text(&output.stderr);

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains("ERR_PNPM_NO_LOCKFILE"), "got: {stderr:?}");
    assert!(
        stdout.trim().is_empty(),
        "stdout unchanged when stderr has the reason, got: {stdout:?}"
    );
}

#[test]
fn install_failure_real_scoped_404_is_shown() {
    // Real pnpm 10 stdout for the #2023 shape: `%2F` in the URL, U+2009 padding.
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/pnpm_install_fetch_404_scoped_raw.txt");
    let temp = tempfile::tempdir().expect("tempdir");
    fake_pnpm(temp.path(), &format!("cat '{}'\nexit 1", fixture.display()));

    let output = run_rtk(temp.path(), &["pnpm", "install"]);
    let stdout = text(&output.stdout);

    assert_eq!(output.status.code(), Some(1), "exit code must propagate");
    assert!(stdout.contains("ERR_PNPM_FETCH_404"), "got: {stdout:?}");
    assert!(stdout.contains("@ferr079-nope%2Fpkg-zz"), "got: {stdout:?}");
    assert!(!stdout.contains("Progress:"), "got: {stdout:?}");
}

#[test]
fn install_failure_with_blank_stderr_shows_stdout_reason() {
    // stderr holding only a newline carries no reason: stdout must be shown.
    let temp = tempfile::tempdir().expect("tempdir");
    fake_pnpm(
        temp.path(),
        "echo 'ERR_PNPM_FETCH_404 GET https://registry.npmjs.org/@a%2Fb: Not Found - 404'\n\
         echo >&2\n\
         exit 1",
    );

    let output = run_rtk(temp.path(), &["pnpm", "install"]);
    let stdout = text(&output.stdout);

    assert_eq!(output.status.code(), Some(1), "exit code must propagate");
    assert!(stdout.contains("ERR_PNPM_FETCH_404"), "got: {stdout:?}");
}

#[test]
fn install_failure_with_only_noise_on_stdout_shows_it_raw() {
    // Nothing but progress and the `+` bar: the filter keeps nothing, and an
    // empty output must not hide the failure, so stdout is shown as is.
    let temp = tempfile::tempdir().expect("tempdir");
    fake_pnpm(
        temp.path(),
        "echo 'Progress: resolved 1, reused 0, downloaded 0, added 0'\n\
         echo '+'\n\
         exit 2",
    );

    let output = run_rtk(temp.path(), &["pnpm", "install"]);
    let stdout = text(&output.stdout);

    assert_eq!(output.status.code(), Some(2), "exit code must propagate");
    assert_eq!(
        stdout, "Progress: resolved 1, reused 0, downloaded 0, added 0\n+\n",
        "got: {stdout:?}"
    );
}

#[test]
fn list_failure_from_a_wrapper_shows_every_stdout_line() {
    // pnpm reports list errors on stderr; a wrapper may refuse on stdout (#4858).
    // Every line is the reason, including the ones without an error keyword.
    let temp = tempfile::tempdir().expect("tempdir");
    fake_pnpm(
        temp.path(),
        "echo 'BLOCKED by policy: pnpm list is not allowed here'\n\
         echo '  ask an admin to allow it in .policy.yml'\n\
         echo 'ERR_POLICY_DENIED'\n\
         exit 1",
    );

    let output = run_rtk(temp.path(), &["pnpm", "list"]);
    let stdout = text(&output.stdout);

    assert_eq!(output.status.code(), Some(1), "exit code must propagate");
    assert!(stdout.contains("BLOCKED by policy"), "got: {stdout:?}");
    assert!(
        stdout.contains("  ask an admin to allow it in .policy.yml"),
        "got: {stdout:?}"
    );
    assert!(stdout.contains("ERR_POLICY_DENIED"), "got: {stdout:?}");
}

#[test]
fn typecheck_groups_errors_by_file_and_propagates_exit_code() {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pnpm_typecheck_errors_raw.txt");
    let temp = tempfile::tempdir().expect("tempdir");
    fake_pnpm(temp.path(), &format!("cat '{}'\nexit 2", fixture.display()));

    let output = run_rtk(temp.path(), &["pnpm", "typecheck"]);
    let stdout = text(&output.stdout);

    assert_eq!(output.status.code(), Some(2), "exit code must propagate");
    assert!(
        stdout.contains("TypeScript: 8 errors in 3 files"),
        "got: {stdout:?}"
    );
    assert!(
        stdout.contains("src/api/auth.ts (5 errors)"),
        "got: {stdout:?}"
    );
    assert!(
        stdout.contains("src/components/UserCard.ts (2 errors)"),
        "got: {stdout:?}"
    );
    assert!(
        stdout.contains("src/utils/retry.ts (1 errors)"),
        "got: {stdout:?}"
    );
    assert!(stdout.contains("TS2322 Type "), "got: {stdout:?}");
    assert!(stdout.contains("TS2345 Argument "), "got: {stdout:?}");
    assert!(
        !stdout.contains("/project/apps/dashboard/"),
        "script root prefix must be stripped, got: {stdout:?}"
    );
    assert!(
        !stdout.contains("The expected type comes from"),
        "expected-type noise must be stripped, got: {stdout:?}"
    );
    assert!(
        !stdout.contains("ELIFECYCLE"),
        "pnpm lifecycle footer must be stripped, got: {stdout:?}"
    );
    assert!(
        !stdout.contains("Update available"),
        "pnpm update notifier box must be stripped, got: {stdout:?}"
    );
}

#[test]
fn typecheck_clean_run_collapses_boilerplate_to_single_line() {
    let temp = tempfile::tempdir().expect("tempdir");
    fake_pnpm(
        temp.path(),
        "echo ''\n\
         echo '> @acme/dashboard@1.4.2 typecheck /project/apps/dashboard'\n\
         echo '> tsc --noEmit'\n\
         echo ''\n\
         exit 0",
    );

    let output = run_rtk(temp.path(), &["pnpm", "typecheck"]);
    let stdout = text(&output.stdout);

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(stdout.trim(), "TypeScript: No errors found");
}

#[test]
fn typecheck_non_ts_script_failure_is_never_reported_as_clean() {
    let temp = tempfile::tempdir().expect("tempdir");
    fake_pnpm(
        temp.path(),
        "echo 'ERR_PNPM_NO_SCRIPT  Missing script: typecheck'\nexit 1",
    );

    let output = run_rtk(temp.path(), &["pnpm", "typecheck"]);
    let stdout = text(&output.stdout);

    assert_eq!(output.status.code(), Some(1));
    assert!(
        stdout.contains("ERR_PNPM_NO_SCRIPT"),
        "failure reason must survive, got: {stdout:?}"
    );
    assert!(
        !stdout.contains("No errors found"),
        "non-zero exit must never claim no errors, got: {stdout:?}"
    );
}

#[test]
fn typecheck_forwards_workspace_flags_before_subcommand_and_script_args_after() {
    let temp = tempfile::tempdir().expect("tempdir");
    let argv_file = temp.path().join("argv.txt");
    fake_pnpm(
        temp.path(),
        &format!(
            "printf '%s\\n' \"$@\" > '{}'\n\
             echo '> @acme/web@1.0.0 typecheck /project/apps/web'\n\
             echo '> tsc --noEmit --pretty false'\n\
             exit 0",
            argv_file.display()
        ),
    );

    let output = run_rtk(
        temp.path(),
        &[
            "pnpm",
            "-r",
            "--filter",
            "@acme/web",
            "typecheck",
            "--pretty",
            "false",
        ],
    );
    let stdout = text(&output.stdout);
    let recorded = fs::read_to_string(&argv_file).expect("read argv");
    let argv: Vec<&str> = recorded.lines().collect();

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(stdout.trim(), "TypeScript: No errors found");
    assert_eq!(
        argv,
        vec!["-r", "--filter=@acme/web", "typecheck", "--pretty", "false"]
    );
}

#[test]
fn run_typecheck_routes_through_typecheck_filter() {
    let temp = tempfile::tempdir().expect("tempdir");
    let argv_file = temp.path().join("argv.txt");
    fake_pnpm(
        temp.path(),
        &format!(
            "printf '%s\\n' \"$@\" > '{}'\n\
             echo '> @acme/api@1.0.0 typecheck /project/packages/api'\n\
             echo '> tsc --noEmit'\n\
             echo 'src/index.ts(12,5): error TS2322: Type '\"'\"'number'\"'\"' is not assignable to type '\"'\"'string'\"'\"'.'\n\
             exit 2",
            argv_file.display()
        ),
    );

    let output = run_rtk(temp.path(), &["pnpm", "-r", "run", "typecheck"]);
    let stdout = text(&output.stdout);
    let recorded = fs::read_to_string(&argv_file).expect("read argv");
    let argv: Vec<&str> = recorded.lines().collect();

    assert_eq!(output.status.code(), Some(2));
    assert_eq!(argv, vec!["-r", "run", "typecheck"]);
    assert!(
        stdout.contains("TypeScript: 1 errors in 1 files"),
        "got: {stdout:?}"
    );
    assert!(
        stdout.contains("src/index.ts (1 errors)"),
        "got: {stdout:?}"
    );
    assert!(
        stdout.contains("L12: TS2322 Type 'number'"),
        "got: {stdout:?}"
    );
}

#[test]
fn typecheck_keeps_mixed_workspace_failures_without_tee() {
    // Captured from pnpm 10.32.1 and TypeScript 5.9.3 with
    // `pnpm -r --stream --no-bail --workspace-concurrency=1 typecheck`.
    let raw = include_str!("fixtures/pnpm_typecheck_mixed_failure_raw.txt");
    let temp = tempfile::tempdir().expect("tempdir");
    let fixture = temp.path().join("pnpm-output.txt");
    fs::write(&fixture, raw).expect("write fixture");
    fake_pnpm(temp.path(), &format!("cat '{}'\nexit 1", fixture.display()));

    let output = rtk_with_pnpm(temp.path(), &["pnpm", "-r", "typecheck"])
        .env("RTK_TEE", "0")
        .output()
        .expect("run rtk");
    let stdout = text(&output.stdout);

    assert_eq!(output.status.code(), Some(1), "exit code must propagate");
    assert!(
        stdout.contains("TypeScript: 6 errors in 2 files"),
        "{stdout}"
    );
    assert_eq!(stdout.matches("TS2322").count(), 6, "{stdout}");
    for (workspace, expected_type) in [("apps/web", "string"), ("packages/api", "boolean")] {
        let group = stdout
            .split("\n\n")
            .find(|group| group.starts_with(&format!("{workspace}/src/index.ts (3 errors)\n")))
            .unwrap_or_else(|| panic!("missing {workspace} group in:\n{stdout}"));
        for line in 1..=3 {
            assert!(
                group.contains(&format!(
                    "L{line}: TS2322 Type 'number' is not assignable to type '{expected_type}'."
                )),
                "{group}"
            );
        }
    }
    assert!(
        stdout.contains("packages/codegen typecheck: sh: 1: rtk-fixture-codegen: not found"),
        "{stdout}"
    );
    assert!(stdout.contains("spawn ENOENT"), "{stdout}");
    assert!(
        !stdout.contains("const workspaceTypecheckValue"),
        "{stdout}"
    );
    assert!(!stdout.contains("Scope:"), "{stdout}");
    assert!(
        rtk_text::estimate_tokens(&stdout) * 5 <= rtk_text::estimate_tokens(raw) * 4,
        "expected at least 20% token savings, got:\n{stdout}"
    );
}

#[test]
fn typecheck_keeps_short_mixed_output_on_guard_fallback() {
    let temp = tempfile::tempdir().expect("tempdir");
    let raw = "a(1,1): error TS1: x\nscript failed\n";
    fake_pnpm(temp.path(), &format!("printf '%s' '{raw}'\nexit 7"));

    let output = rtk_with_pnpm(temp.path(), &["pnpm", "typecheck"])
        .env("RTK_TEE", "0")
        .output()
        .expect("run rtk");

    assert_eq!(output.status.code(), Some(7));
    assert_eq!(text(&output.stdout), raw);
}

#[test]
fn typecheck_non_tsc_script_keeps_its_output() {
    // `"typecheck": "pyright"`: RTK cannot read pyright output, so the run is
    // shown as printed instead of being summarised as TypeScript success.
    let temp = tempfile::tempdir().expect("tempdir");
    fake_pnpm(
        temp.path(),
        "echo '> app@1.0.0 typecheck /tmp/app'\n\
         echo '> pyright'\n\
         echo '0 errors, 0 warnings, 0 informations'\n\
         exit 0",
    );

    let output = run_rtk(temp.path(), &["pnpm", "typecheck"]);
    let stdout = text(&output.stdout);

    assert_eq!(output.status.code(), Some(0));
    assert!(stdout.contains("> pyright"), "got: {stdout:?}");
    assert!(stdout.contains("0 errors, 0 warnings"), "got: {stdout:?}");
    assert!(!stdout.contains("TypeScript"), "got: {stdout:?}");
}

#[test]
fn typecheck_restores_the_double_dash_before_script_args() {
    // clap consumes the `--` separating `typecheck` from the script flags;
    // without restoring it pnpm parses `--watch` itself, and the passthrough
    // check in `run_typecheck` never sees the watch flag.
    let temp = tempfile::tempdir().expect("tempdir");
    let argv_file = temp.path().join("argv.txt");
    fake_pnpm(
        temp.path(),
        &format!("printf '%s\\n' \"$@\" > '{}'\nexit 0", argv_file.display()),
    );

    let output = run_rtk(temp.path(), &["pnpm", "typecheck", "--", "--watch"]);
    let recorded = fs::read_to_string(&argv_file).expect("read argv");
    let argv: Vec<&str> = recorded.lines().collect();

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(argv, vec!["typecheck", "--", "--watch"]);
}
