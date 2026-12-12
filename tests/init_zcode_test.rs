//! Integration tests for ZCode init: hook install into `~/.zcode/cli/config.json`
//! (or project-local `.zcode/config.json`), idempotency, legacy-flat migration,
//! and uninstall.
//!
//! Unix only: the install resolves agent directories through the home
//! directory, and only Unix takes that from `$HOME`.
#![cfg(unix)]

use std::fs;
use std::process::Stdio;
use tempfile::TempDir;

mod common;

fn run_rtk_init(cwd: &std::path::Path, home: &std::path::Path, args: &[&str]) {
    let output = common::rtk_command()
        .arg("init")
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("RTK_DB_PATH", home.join("rtk.db"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("RTK_TELEMETRY_DISABLED", "1")
        .stdin(Stdio::null())
        .output()
        .expect("run rtk init");

    assert!(
        output.status.success(),
        "rtk init {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn global_config(home: &std::path::Path) -> std::path::PathBuf {
    home.join(".zcode/cli/config.json")
}

fn read_json(path: &std::path::Path) -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn test_zcode_global_install_creates_config_with_enabled_gate() {
    let ws = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();

    run_rtk_init(ws.path(), home.path(), &["-g", "--agent", "zcode"]);

    let path = global_config(home.path());
    assert!(path.exists(), "config.json should be created");
    let v = read_json(&path);
    assert_eq!(v["hooks"]["enabled"], true, "hooks.enabled gate must be set");
    let pre = v["hooks"]["events"]["PreToolUse"].as_array().unwrap();
    assert_eq!(pre.len(), 1);
    assert_eq!(pre[0]["matcher"], "Bash");
    let hooks = pre[0]["hooks"].as_array().unwrap();
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0]["type"], "command");
    assert_eq!(hooks[0]["command"], "rtk hook claude");
    // The flat location is invalid in ZCode's strict config schema and must
    // never be written.
    assert!(
        v["hooks"].get("PreToolUse").is_none(),
        "event arrays must live under hooks.events, not flat under hooks"
    );
}

#[test]
fn test_zcode_global_install_is_idempotent() {
    let ws = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();

    run_rtk_init(ws.path(), home.path(), &["-g", "--agent", "zcode"]);
    run_rtk_init(ws.path(), home.path(), &["-g", "--agent", "zcode"]);

    let v = read_json(&global_config(home.path()));
    let pre = v["hooks"]["events"]["PreToolUse"].as_array().unwrap();
    assert_eq!(pre.len(), 1, "re-running init must not duplicate the entry");
    let hooks = pre[0]["hooks"].as_array().unwrap();
    assert_eq!(hooks.len(), 1);
}

#[test]
fn test_zcode_install_reuses_existing_bash_group_and_preserves_content() {
    let ws = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let path = global_config(home.path());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        r#"{
            "model": "custom",
            "hooks": {
                "enabled": true,
                "events": {
                    "PreToolUse": [
                        {
                            "matcher": "Bash",
                            "hooks": [{ "type": "command", "command": "echo user-hook" }]
                        },
                        {
                            "matcher": "Read",
                            "hooks": [{ "type": "command", "command": "echo read-hook" }]
                        }
                    ]
                }
            }
        }"#,
    )
    .unwrap();

    run_rtk_init(ws.path(), home.path(), &["-g", "--agent", "zcode"]);

    let v = read_json(&path);
    assert_eq!(v["model"], "custom", "unrelated content must survive");
    let pre = v["hooks"]["events"]["PreToolUse"].as_array().unwrap();
    assert_eq!(pre.len(), 2, "must reuse the Bash group, not add a new one");
    let bash_hooks = pre[0]["hooks"].as_array().unwrap();
    assert_eq!(bash_hooks.len(), 2);
    assert_eq!(bash_hooks[0]["command"], "echo user-hook");
    assert_eq!(bash_hooks[1]["command"], "rtk hook claude");
    let read_hooks = pre[1]["hooks"].as_array().unwrap();
    assert_eq!(read_hooks.len(), 1);
}

#[test]
fn test_zcode_uninstall_removes_hook_but_preserves_other_content() {
    let ws = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();

    run_rtk_init(ws.path(), home.path(), &["-g", "--agent", "zcode"]);
    run_rtk_init(ws.path(), home.path(), &["-g", "--agent", "zcode", "--uninstall"]);

    let v = read_json(&global_config(home.path()));
    assert!(
        v.get("hooks").is_none() || v["hooks"].get("events").is_none(),
        "RTK PreToolUse entry must be removed"
    );
}

#[test]
fn test_zcode_uninstall_preserves_user_hooks_and_enabled_gate() {
    let ws = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let path = global_config(home.path());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        r#"{
            "model": "custom",
            "hooks": {
                "enabled": true,
                "events": {
                    "PreToolUse": [
                        {
                            "matcher": "Bash",
                            "hooks": [
                                { "type": "command", "command": "echo user-hook" },
                                { "type": "command", "command": "rtk hook claude" }
                            ]
                        }
                    ]
                }
            }
        }"#,
    )
    .unwrap();

    run_rtk_init(ws.path(), home.path(), &["-g", "--agent", "zcode", "--uninstall"]);

    let v = read_json(&path);
    assert_eq!(v["model"], "custom");
    assert_eq!(v["hooks"]["enabled"], true, "the enabled gate must survive");
    let bash_hooks = v["hooks"]["events"]["PreToolUse"][0]["hooks"]
        .as_array()
        .unwrap();
    assert_eq!(bash_hooks.len(), 1);
    assert_eq!(bash_hooks[0]["command"], "echo user-hook");
}

#[test]
fn test_zcode_project_scope_installs_into_project_zcode_dir() {
    let ws = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();

    run_rtk_init(ws.path(), home.path(), &["--agent", "zcode"]);

    let path = ws.path().join(".zcode/config.json");
    assert!(path.exists(), "project config.json should be created");
    let v = read_json(&path);
    assert_eq!(v["hooks"]["enabled"], true);
    assert_eq!(v["hooks"]["events"]["PreToolUse"][0]["matcher"], "Bash");
    assert!(!global_config(home.path()).exists(), "global config untouched");
}
