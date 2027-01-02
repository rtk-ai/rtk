mod common;
use std::fs;
use std::path::Path;
use std::process::Output;

fn history(cmd: &str) -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".claude/projects/demo");
    fs::create_dir_all(&dir).unwrap();
    let entry = serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","id":"a","input":{"command":cmd}}]}});
    let result = serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"a","content":"output"}]}});
    fs::write(dir.join("demo.jsonl"), format!("{entry}\n{result}\n")).unwrap();
    home
}

fn discover(home: &Path, args: &[&str]) -> Output {
    common::rtk_command()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .current_dir(home)
        .args(["discover", "--all"])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn preview_then_apply_once() {
    let tmp = history("git status");
    let home = tmp.path();
    let settings = home.join(".claude/settings.json");
    let backup = home.join(".claude/settings.json.bak");
    let old = r#"{"env":{"KEEP":"yes"},"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"other"}]}]}}"#;
    fs::write(&settings, old).unwrap();
    let preview = discover(home, &["--plan"]);
    assert!(preview.status.success(), "{preview:?}");
    assert!(!String::from_utf8_lossy(&preview.stderr).contains("[y/N]"));
    assert!(
        String::from_utf8_lossy(&preview.stdout).contains("[dry-run]"),
        "{preview:?}"
    );
    assert_eq!(fs::read_to_string(&settings).unwrap(), old);
    assert!(!backup.exists());
    let apply = || discover(home, &["--apply", "--yes"]);
    assert!(apply().status.success());
    let patched = fs::read_to_string(&settings).unwrap();
    assert!(
        patched.contains("rtk hook claude")
            && patched.contains("other")
            && patched.contains("KEEP")
    );
    assert!(apply().status.success());
    assert_eq!(fs::read_to_string(&settings).unwrap(), patched);
    assert_eq!(fs::read_to_string(backup).unwrap(), old);
}

#[test]
fn unknown_commands_cannot_install_hooks() {
    let tmp = history("frobnicate-unknown foo");
    let out = discover(tmp.path(), &["--apply", "--yes", "--limit", "0"]);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("frobnicate-unknown"),
        "{out:?}"
    );
    assert!(out.status.success(), "{out:?}");
    assert!(!tmp.path().join(".claude/settings.json").exists());
}

#[test]
fn reject_incompatible_options() {
    let tmp = history("git status");
    for args in [
        &["--yes"][..],
        &["--plan", "--apply"],
        &["--apply", "--yes", "--format", "json"],
    ] {
        assert!(!discover(tmp.path(), args).status.success());
    }
    assert!(!tmp.path().join(".claude/settings.json").exists());
}

#[test]
fn piped_apply_requires_consent_and_invalid_settings_survive() {
    let tmp = history("git status");
    let home = tmp.path();
    let settings = home.join(".claude/settings.json");
    let out = discover(home, &["--apply"]);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("[dry-run]"));
    assert!(!settings.exists());
    fs::write(&settings, "{bad json").unwrap();
    assert!(!discover(home, &["--apply", "--yes"]).status.success());
    assert_eq!(fs::read_to_string(settings).unwrap(), "{bad json");
}

#[test]
fn project_hook_prevents_global_install() {
    let tmp = history("git status");
    let home = tmp.path();
    let dir = home.join(".claude");
    fs::write(dir.join("settings.local.json"),r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"rtk hook claude"}]}]}}"#).unwrap();
    let out = discover(home, &["--apply", "--yes"]);
    assert!(out.status.success(), "{out:?}");
    assert!(!dir.join("settings.json").exists());
}
