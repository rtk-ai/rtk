use std::io::Write;
use std::process::Stdio;

mod common;

fn pipe(filter: &str, input: &str) -> String {
    let mut child = common::rtk_command()
        .args(["pipe", "-f", filter])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rtk pipe");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(input.as_bytes())
        .expect("write input");
    let out = child.wait_with_output().expect("read output");
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stderr.is_empty(), "unexpected stderr: {:?}", out.stderr);
    String::from_utf8(out.stdout).expect("UTF-8 output")
}

#[test]
fn pytest_keeps_configuration_results_and_failure_locations() {
    let input = concat!(
        "============================= test session starts ==============================\n",
        "platform darwin -- Python 3.12.4, pytest-8.3.2, pluggy-1.5.0\n",
        "rootdir: /work/tailspin\nconfigfile: pyproject.toml\nplugins: anyio-4.4.0\n",
        "collected 2 items\n\n",
        "tests/test_echo.py::test_capture[é] \x1b[32mPASSED\x1b[0m  [ 50%]\n",
        "tests/test_echo.py::test_session FAILED              [100%]\n",
        "====================== FAILURES ======================\n",
        "____________________ test_session ____________________\n",
        "E       AssertionError: missing session\n",
        "tests/test_echo.py:42: AssertionError\n",
        "=============== short test summary info ==============\n",
        "FAILED tests/test_echo.py::test_session - AssertionError\n",
        "=============== 1 failed, 1 passed in 0.21s ==========\n",
    );
    assert_eq!(pipe("pytest", input), input);
}

#[test]
fn cargo_and_alias_keep_test_rows_and_emit_the_failure_result_once() {
    let input = concat!(
        "   Compiling tailspin-host v0.9.7 (/work/tailspin)\r\n",
        "     Running unittests src/lib.rs (target/debug/deps/tailspin-deadbeef)\r\n",
        "running 3 tests\r\n",
        "test tool_manager::spawn ... ok\r\n",
        "test tool_manager::echo ... FAILED\r\n",
        "test tool_manager::close ... ok\r\n\r\n",
        "failures:\r\n\r\n---- tool_manager::echo stdout ----\r\n",
        "thread 'tool_manager::echo' panicked at src/lib.rs:10:5:\r\n",
        "unexpected exit\r\n\r\nfailures:\r\n    tool_manager::echo\r\n\r\n",
        "test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\r\n",
        "error: test failed, to rerun pass `--lib`",
    );
    for filter in ["cargo-test", "cargo"] {
        assert_eq!(pipe(filter, input), input);
    }
}

#[test]
fn log_keeps_assignments_paths_sessions_and_complete_errors_in_order() {
    let input = concat!(
        "2026-10-16 12:00:00 INFO TAILSPIN_TELEMETRY_CAPTURE_CONTENT=true\n",
        "2026-10-16 12:00:01 INFO spawn python /work/tailspin/telemetry_extractor.py\n",
        "2026-10-16 12:00:02 INFO session=RTK-ECHO-7f3a\n",
        "2026-10-16 12:00:03 INFO reading pyproject.toml\n",
        "2026-10-16 12:00:04 INFO /work/tailspin/src/main.rs:45:9\n",
        "2026-10-16 12:00:05 ERROR rtk exited code=127 argv=[\"rtk\",\"pipe\",\"-f\",\"pytest\"] while running telemetry_extractor.py",
    );
    assert_eq!(pipe("log", input), input);
}

#[test]
fn log_does_not_fold_distinct_messages_or_repeated_identifiers() {
    let records = [
        "INFO failed\n",
        "INFO timeout\n",
        "INFO panic\n",
        "INFO session delta\n",
        "INFO heartbeat session=RTK-ECHO-7f3a\n",
        "ERROR connection refused\n",
    ]
    .map(|line| line.repeat(20))
    .concat();
    let heartbeat = "2026-10-16 12:00:00 INFO heartbeat\n";
    let input = format!("ERROR before\n{}{records}", heartbeat.repeat(20));
    assert_eq!(
        pipe("log", &input),
        format!("ERROR before\n[×20] {heartbeat}{records}")
    );
}

#[test]
fn compact_runs_stay_between_the_original_records() {
    let pytest = "........................................   [100%]\r\n40 passed in 0.12s\r\n";
    let cargo = "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.12s\r\n";
    let log = "INFO heartbeat\r\n".repeat(40);
    for (filter, run, marker) in [
        ("pytest", pytest, "40 passed"),
        ("cargo-test", cargo, "2 passed"),
        ("log", log.as_str(), "[×40] INFO heartbeat"),
    ] {
        let compact = pipe(filter, run);
        assert!(compact.contains(marker), "{compact}");
        assert!(compact.len() < run.len(), "{compact}");
        let boundary = "session=RTK-ECHO-7f3a  \r\n";
        let last = "  src/lib.rs:12:3: error: bad value";
        let input = format!("{boundary}{run}{boundary}{last}");
        let summary = compact.trim_end();
        assert_eq!(
            pipe(filter, &input),
            format!("{boundary}{summary}\r\n{boundary}{last}")
        );
    }
}
