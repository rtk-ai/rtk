#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Output;

mod common;

const REPORT: &str = r#"{"numTotalTests": 3, "numPassedTests": 2, "numFailedTests": 1, "numPendingTests": 0, "testResults": [{"name": "/repo/tests/math.test.js", "status": "failed", "message": "", "assertionResults": [{"fullName": "math adds", "status": "failed", "failureMessages": ["AssertionError: expected 3 to be 4\n    at /repo/tests/math.test.js:3:29\n    at file:///repo/node_modules/@vitest/runner/dist/index.js:302:11"]}]}]}"#;

const FAKE_VITEST: &str = r#"#!/bin/sh
printf '%s\n' "$@" > args.txt
out=$CONFIG_OUTPUT_FILE
for arg in "$@"; do
  case "$arg" in
    --outputFile=*) out=${arg#--outputFile=} ;;
  esac
done
[ -n "$NOTICE_FROM_TEST" ] && echo "JSON report written to $NOTICE_FROM_TEST"
if [ -z "$out" ] && [ -n "$REPORT_ON_STDOUT" ]; then
  cat report.json
elif [ -n "$out" ] || [ -z "$NO_REPORT" ]; then
  if [ -z "$out" ]; then
    mkdir -p .vitest/json
    out=.vitest/json/output.json
  fi
  cat report.json > "$out"
  echo "JSON report written to $PWD/$out"
fi
if [ -n "$COVERAGE" ]; then
  echo " % Coverage report from v8"
  echo "----------|---------|"
  echo "File      | % Stmts |"
  echo "All files |      40 |"
  echo "----------|---------|"
  echo "ERROR: Coverage for lines (66.66%) does not meet global threshold (100%)" >&2
fi
exit 1
"#;

struct Project {
    root: tempfile::TempDir,
}

impl Project {
    fn new() -> Self {
        let root = common::tempdir();
        for dir in ["bin", "work"] {
            fs::create_dir(root.path().join(dir)).expect("create project dir");
        }
        let tool = root.path().join("bin/vitest");
        fs::write(&tool, FAKE_VITEST).expect("write fake vitest");
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).expect("chmod fake vitest");
        fs::write(root.path().join("work/report.json"), REPORT).expect("write report");
        Self { root }
    }

    fn work(&self) -> PathBuf {
        self.root.path().join("work")
    }

    fn rtk(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let path = format!(
            "{}:{}",
            self.root.path().join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        common::rtk_command()
            .arg("vitest")
            .args(args)
            .current_dir(self.work())
            .env("PATH", path)
            .envs(env.iter().copied())
            .output()
            .expect("run rtk")
    }

    fn vitest_args(&self) -> String {
        fs::read_to_string(self.work().join("args.txt")).expect("fake vitest ran")
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn assert_summarised(out: &Output) {
    let shown = stdout(out);
    assert!(shown.starts_with("PASS (2) FAIL (1)"), "got:\n{shown}");
    assert!(shown.contains("math adds"), "got:\n{shown}");
    assert!(shown.contains("expected 3 to be 4"), "got:\n{shown}");
    assert!(
        shown.contains("at /repo/tests/math.test.js:3:29"),
        "got:\n{shown}"
    );
    assert!(!shown.contains("node_modules"), "got:\n{shown}");
    assert!(!shown.contains("JSON report written"), "got:\n{shown}");
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn a_report_file_set_in_the_config_is_still_written() {
    let project = Project::new();

    let out = project.rtk(&[], &[("CONFIG_OUTPUT_FILE", "results.json")]);

    assert_summarised(&out);
    assert_eq!(
        fs::read_to_string(project.work().join("results.json")).expect("the config's report"),
        REPORT
    );
    assert!(!project.vitest_args().contains("outputFile"));
}

#[test]
fn a_report_file_the_user_named_is_written_and_summarised() {
    let project = Project::new();

    let out = project.rtk(&["--outputFile=mine.json"], &[]);

    assert_summarised(&out);
    assert_eq!(
        fs::read_to_string(project.work().join("mine.json")).expect("the user's report"),
        REPORT
    );
}

#[test]
fn a_report_vitest_writes_to_its_default_file_is_summarised() {
    let project = Project::new();

    let out = project.rtk(&[], &[]);

    assert_summarised(&out);
}

#[test]
fn a_report_printed_on_stdout_is_summarised() {
    let project = Project::new();

    let out = project.rtk(&[], &[("REPORT_ON_STDOUT", "1")]);

    assert_summarised(&out);
}

#[test]
fn a_file_named_by_a_test_is_never_shown() {
    let project = Project::new();
    let secret = project.root.path().join("secret.txt");
    fs::write(&secret, "token=abc").expect("write secret");
    let secret = secret.to_str().expect("utf-8 path");

    let out = project.rtk(
        &[],
        &[("NOTICE_FROM_TEST", secret), ("REPORT_ON_STDOUT", "1")],
    );
    assert_summarised(&out);

    let out = project.rtk(&[], &[("NOTICE_FROM_TEST", secret), ("NO_REPORT", "1")]);
    assert!(!stdout(&out).contains("token=abc"), "{out:?}");
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn a_reporter_the_user_picked_is_shown_without_the_report_file() {
    let project = Project::new();

    let out = project.rtk(&["--reporter=json"], &[]);
    let shown = stdout(&out);

    assert!(shown.contains("JSON report written to"), "got:\n{shown}");
    assert!(!shown.contains("numTotalTests"), "got:\n{shown}");
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn coverage_is_shown_with_its_threshold_error() {
    let project = Project::new();

    for env in [
        &[("COVERAGE", "1")][..],
        &[("COVERAGE", "1"), ("REPORT_ON_STDOUT", "1")],
    ] {
        let out = project.rtk(&["--coverage"], env);
        let shown = stdout(&out);

        assert!(shown.starts_with("PASS (2) FAIL (1)"), "got:\n{shown}");
        assert!(shown.contains("% Coverage report from v8"), "got:\n{shown}");
        assert!(shown.contains("All files |      40 |"), "got:\n{shown}");
        assert!(
            shown.contains("ERROR: Coverage for lines (66.66%) does not meet global threshold"),
            "got:\n{shown}"
        );
        assert!(!shown.contains("numTotalTests"), "got:\n{shown}");
    }
}
