//! Regression coverage for cmd.exe argument forwarding (#4333).
//! These launch the built RTK binary, not a model of cmd's parser.
#![cfg(windows)]

mod common;

use std::process::{Command, Output, Stdio};

fn invocation(route: &[&str], program: &str) -> Command {
    let mut command = common::rtk_command();
    command.args(route).arg(program).stdin(Stdio::null());
    command
}

fn assert_lines(output: &Output, expected: &[&str]) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "status={:?}, stdout={stdout:?}, stderr={stderr:?}",
        output.status
    );
    let lines: Vec<_> = stdout.lines().map(str::trim_end).collect();
    assert_eq!(lines, expected, "stderr={stderr:?}");
}

const ROUTES: &[&[&str]] = &[&[], &["proxy"], &["run"]];

#[test]
fn quoted_echo_survives_passthrough_proxy_and_direct_run() {
    for route in ROUTES {
        for program in ["cmd", "CMD.EXE"] {
            let output = invocation(route, program)
                .args(["/D", "/C", r#"echo "a b""#])
                .output()
                .expect("run RTK with cmd");
            assert_lines(&output, &[r#""a b""#]);
        }
    }
}

#[test]
fn if_exist_handles_a_quoted_path_without_relying_on_git_installation() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let path = dir.path().join("dir with spaces & (parentheses)");
    std::fs::create_dir(&path).expect("create fixture directory");
    let path = path.join("probe.txt");
    std::fs::write(&path, "fixture").expect("write fixture");
    let script = format!(
        r#"if exist "{}" (echo FOUND) else (echo MISSING)"#,
        path.display()
    );

    for route in ROUTES {
        let output = invocation(route, "cmd.exe")
            .args(["/D", "/C", &script])
            .output()
            .expect("run if exist");
        assert_lines(&output, &["FOUND"]);
    }
}

#[test]
fn quoted_executable_path_works_with_absolute_cmd_path() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let program = dir.path().join("rtk copy.exe");
    std::fs::copy(common::rtk_command().get_program(), &program).expect("copy RTK fixture");
    let cmd = which::which("cmd.exe").expect("resolve cmd.exe");
    let script = format!(r#""{}" --version"#, program.display());

    for route in ROUTES {
        let output = invocation(route, cmd.to_str().expect("cmd path is UTF-8"))
            .args(["/D", "/C", &script])
            .output()
            .expect("run quoted executable");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "stdout={stdout:?}, stderr={stderr:?}"
        );
        assert!(
            stdout.starts_with("rtk "),
            "stdout={stdout:?}, stderr={stderr:?}"
        );
    }
}

#[test]
fn split_command_fragments_are_joined_as_one_script() {
    for route in ROUTES {
        let output = invocation(route, "cmd.exe")
            .args(["/D", "/C", "echo", r#""a b""#, "&", "echo", "done"])
            .output()
            .expect("run split script");
        assert_lines(&output, &[r#""a b""#, "done"]);
    }
}

#[test]
fn k_mode_preserves_options_expansion_and_exit_status() {
    for route in ROUTES {
        let output = invocation(route, "cmd.exe")
            .args([
                "/D",
                "/S",
                "/V:ON",
                "/K",
                r#"set RTK_4333=ok& echo "!RTK_4333!"& exit 7"#,
            ])
            .output()
            .expect("run terminating /K script");
        assert_eq!(output.status.code(), Some(7), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), r#""ok""#);
    }
}

#[test]
fn quoted_redirection_remains_text_instead_of_creating_a_file() {
    let dir = tempfile::tempdir().expect("temporary directory");
    for route in ROUTES {
        let output = invocation(route, "cmd.exe")
            .current_dir(dir.path())
            .args(["/D", "/C", r#"echo "x > stray""#])
            .output()
            .expect("run quoted redirection");
        assert_lines(&output, &[r#""x > stray""#]);
        assert!(!dir.path().join("stray").exists());
    }
}

#[test]
fn split_executable_path_retains_its_argument_boundaries() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let program = dir.path().join("rtk copy.exe");
    std::fs::copy(common::rtk_command().get_program(), &program).expect("copy RTK fixture");
    for route in ROUTES {
        let output = invocation(route, "cmd.exe")
            .args(["/D", "/C"])
            .arg(&program)
            .arg("--version")
            .output()
            .expect("run split executable path");
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).starts_with("rtk "));
    }
}

#[test]
fn attached_c_switch_preserves_embedded_quotes() {
    for route in ROUTES {
        let output = invocation(route, "cmd.exe")
            .args(["/D", r#"/cecho "a b""#])
            .output()
            .expect("run attached /C payload");
        assert_lines(&output, &[r#""a b""#]);
    }
}

#[test]
fn attached_c_switch_with_split_word_keeps_the_command() {
    for route in ROUTES {
        let output = invocation(route, "cmd.exe")
            .args(["/D", "/cecho", "hi"])
            .output()
            .expect("run attached /C with split word");
        assert_lines(&output, &["hi"]);
    }
}

// This test executable doubles as the native argv probe so the integration
// case needs no external compiler. The extra libtest filters follow '--'.
#[test]
#[ignore = "spawned by split_directory_stays_one_native_argument"]
fn forwarded_argv_probe() {
    if std::env::var_os("RTK_CMD_SELF_PROBE").is_none() {
        return;
    }
    let mut args = std::env::args_os().skip_while(|arg| arg != "--").skip(1);
    assert_eq!(
        args.next().as_deref(),
        Some(std::ffi::OsStr::new("forwarded_argv_probe"))
    );
    let directory = std::env::var_os("RTK_CMD_SELF_PROBE").unwrap();
    assert_eq!(args.next().as_ref(), Some(&directory));
    assert_eq!(args.next().as_deref(), Some(std::ffi::OsStr::new("next")));
    assert_eq!(args.next(), None);
    println!("RTK_CMD_ARGV_OK");
}

#[test]
fn split_directory_stays_one_native_argument() {
    let probe = std::env::current_exe().expect("argv probe executable");
    for route in ROUTES {
        for directory in [r"dir space\", r"no-space\"] {
            let output = invocation(route, "cmd.exe")
                .env("RTK_CMD_SELF_PROBE", directory)
                .args(["/D", "/C"])
                .arg(&probe)
                .args([
                    "--ignored",
                    "--exact",
                    "--nocapture",
                    "--",
                    "forwarded_argv_probe",
                    directory,
                    "next",
                ])
                .output()
                .expect("run native argv probe");
            assert!(output.status.success(), "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("RTK_CMD_ARGV_OK"),
                "{output:?}"
            );
        }
    }
}

#[test]
fn trailing_backslash_preserves_a_whole_script_and_split_directory_builtins() {
    let dir = tempfile::tempdir().expect("temporary directory");
    std::fs::create_dir(dir.path().join("dir space")).unwrap();
    std::fs::write(dir.path().join("dir space\\marker.txt"), "fixture").unwrap();
    for route in ROUTES {
        let echo = invocation(route, "cmd.exe")
            .args(["/D", "/C", r"echo a b\"])
            .output()
            .unwrap();
        assert_lines(&echo, &[r"a b\"]);
        let dir_output = invocation(route, "cmd.exe")
            .current_dir(dir.path())
            .args(["/D", "/C", "dir", "/B", r"dir space\"])
            .output()
            .unwrap();
        assert_lines(&dir_output, &["marker.txt"]);
        let exists = invocation(route, "cmd.exe")
            .current_dir(dir.path())
            .args(["/D", "/C", "if", "exist", r"dir space\", "echo", "FOUND"])
            .output()
            .unwrap();
        assert_lines(&exists, &["FOUND"]);
    }
}
