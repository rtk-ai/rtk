//! `rtk test` on a runner it has no parser for: failures come from the whole
//! output when the run is red, and a green run is never reported as failing.
#![cfg(unix)]

mod common;

fn rtk_test(exit_code: i32) -> (Option<i32>, String) {
    let script = format!(
        "echo 'FAIL: test_login broke'; \
         for i in $(seq 1 50); do echo \"PASS: case_$i\"; done; exit {exit_code}"
    );
    let output = common::rtk_command()
        .args(["test", "--shell", "sh", &script])
        .output()
        .expect("Failed to run rtk");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

#[test]
fn a_red_run_shows_the_failure_outside_the_tail() {
    let (code, stdout) = rtk_test(1);
    assert_eq!(code, Some(1));
    assert!(stdout.contains("FAIL: test_login broke"), "{stdout}");
}

#[test]
fn a_green_run_is_not_reported_as_failing() {
    let (code, stdout) = rtk_test(0);
    assert_eq!(code, Some(0));
    assert!(stdout.starts_with("OUTPUT (last 5 lines):"), "{stdout}");
}
