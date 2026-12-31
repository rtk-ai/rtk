use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Output, Stdio};

mod common;

fn run_minimax_hook_in(data_dir: &Path, payload: &str) -> Output {
    let home = common::tempdir();
    let mut child = common::rtk_command()
        .args(["hook", "minimax"])
        .env("HOME", home.path())
        .env("MINIMAX_DATA_DIR", data_dir)
        .env_remove("MAVIS_DATA_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn rtk hook minimax");
    child
        .stdin
        .take()
        .expect("missing hook stdin")
        .write_all(payload.as_bytes())
        .expect("failed to write hook payload");
    child.wait_with_output().expect("hook process failed")
}

fn run_minimax_hook(payload: &str) -> Output {
    let data = common::tempdir();
    run_minimax_hook_in(data.path(), payload)
}

fn bash_payload(command: &str) -> String {
    json!({
        "session_id": "s1",
        "hook_event_name": "PreToolUse",
        "tool_name": "bash",
        "tool_use_id": "t1",
        "cwd": "/tmp",
        "tool_input": {"command": command, "timeout": 30}
    })
    .to_string()
}

#[test]
fn minimax_hook_rewrites_bash_and_preserves_timeout() {
    let out = run_minimax_hook(&bash_payload("git status"));
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).expect("hook stdout should be JSON");
    let updated = &v["hookSpecificOutput"]["updatedInput"];
    assert_eq!(updated["command"], "rtk git status");
    assert_eq!(updated["timeout"], 30);
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "allow");
}

#[test]
fn minimax_hook_stays_silent_when_a_deny_or_ask_matches() {
    let data = common::tempdir();
    fs::write(
        data.path().join("permission.json"),
        r#"{"deny":["bash(git status)"]}"#,
    )
    .unwrap();
    let out = run_minimax_hook_in(data.path(), &bash_payload("git status"));
    assert!(out.status.success());
    assert!(out.stdout.is_empty());

    fs::write(
        data.path().join("permission.json"),
        r#"{"deny":["bash(git:*)"]}"#,
    )
    .unwrap();
    let out = run_minimax_hook_in(data.path(), &bash_payload("git status"));
    assert!(out.status.success());
    assert!(out.stdout.is_empty());

    fs::write(
        data.path().join("permission.json"),
        r#"{"ask":["bash(git status)"]}"#,
    )
    .unwrap();
    let out = run_minimax_hook_in(data.path(), &bash_payload("git status"));
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
}

#[test]
fn minimax_hook_leaves_commands_without_an_allow_rule_to_minimax() {
    for cmd in [
        "cat .env",
        "npm run deploy:prod",
        "cat ~/.ssh/id_rsa",
        "git push --force origin main",
        "gh repo delete me/x --yes",
        "git status && ./deploy.sh",
    ] {
        let out = run_minimax_hook(&bash_payload(cmd));
        assert!(out.status.success());
        assert!(
            out.stdout.is_empty(),
            "{cmd}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    let data = common::tempdir();
    fs::write(
        data.path().join("permission.json"),
        r#"{"deny":["bash(npm run deploy*)"]}"#,
    )
    .unwrap();
    let out = run_minimax_hook_in(data.path(), &bash_payload("npm run deploy:prod"));
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
}

#[test]
fn minimax_hook_check_exits_1_when_git_status_is_denied() {
    let data = common::tempdir();
    let home = common::tempdir();
    fs::write(
        data.path().join("permission.json"),
        r#"{"deny":["bash(git status)"]}"#,
    )
    .unwrap();
    let out = common::rtk_command()
        .args(["hook", "check", "--agent", "minimax", "git status"])
        .env("HOME", home.path())
        .env("MINIMAX_DATA_DIR", data.path())
        .env_remove("MAVIS_DATA_DIR")
        .output()
        .expect("failed to run rtk hook check");
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn minimax_hook_bad_json_exits_zero_with_empty_stdout() {
    let out = run_minimax_hook("{not json");
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
}

fn init_minimax(data_dir: &Path, args: &[&str]) -> Output {
    let home = common::tempdir();
    let mut cmd = common::rtk_command();
    cmd.args(["init", "-g", "--agent", "minimax"])
        .args(args)
        .env("HOME", home.path())
        .env("MINIMAX_DATA_DIR", data_dir)
        .env_remove("MAVIS_DATA_DIR");
    cmd.output().expect("failed to run rtk init")
}

fn snapshot_dir(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        for entry in fs::read_dir(&path).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let rel = path
                    .strip_prefix(dir)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                files.push((rel, fs::read(&path).unwrap()));
            }
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

#[test]
fn minimax_init_binary_installs_and_uninstalls_under_data_dir() {
    let data = common::tempdir();
    let out = init_minimax(data.path(), &[]);
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let plugin = data.path().join("plugins/rtk-rewrite");
    assert!(plugin.join(".minimax-plugin/plugin.json").is_file());
    assert!(plugin.join("hooks/hooks.json").is_file());
    assert!(plugin.join("icon.png").is_file());

    let out = init_minimax(data.path(), &["--uninstall"]);
    assert!(
        out.status.success(),
        "uninstall failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!plugin.exists());
}

#[test]
fn minimax_init_binary_refuses_a_foreign_claude_format_plugin() {
    let data = common::tempdir();
    let plugin = data.path().join("plugins/rtk-rewrite");
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::write(
        plugin.join(".claude-plugin/plugin.json"),
        r#"{"name":"rtk-rewrite","author":"someone-else"}"#,
    )
    .unwrap();
    fs::create_dir_all(plugin.join("scripts")).unwrap();
    fs::write(plugin.join("scripts/hook.sh"), "echo foreign").unwrap();
    let before = snapshot_dir(&plugin);

    let out = init_minimax(data.path(), &[]);
    assert!(!out.status.success());
    assert_eq!(snapshot_dir(&plugin), before);

    let out = init_minimax(data.path(), &["--uninstall"]);
    assert!(
        out.status.success(),
        "uninstall should skip a foreign plugin: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(snapshot_dir(&plugin), before);
}
