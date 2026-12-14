//! Regression coverage for the shared hook configuration I/O.
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;
use tempfile::TempDir;

mod common;

struct HookSandbox {
    _root: TempDir,
    home: PathBuf,
    project: PathBuf,
    factory_home: PathBuf,
}

impl HookSandbox {
    fn new() -> Self {
        let root = TempDir::new().expect("tempdir");
        let home = root.path().join("home");
        let project = root.path().join("project");
        let factory_home = root.path().join("factory-home");
        fs::create_dir_all(home.join(".cursor")).expect("cursor dir");
        // The project-root walk is deliberately bounded inside this sandbox.
        fs::create_dir_all(project.join(".claude")).expect("claude dir");
        fs::create_dir_all(factory_home.join(".factory")).expect("factory home");
        fs::create_dir_all(project.join(".factory")).expect("factory project");
        Self {
            _root: root,
            home,
            project,
            factory_home,
        }
    }

    fn run(&self, hook: &str, payload: Value) -> Value {
        self.run_with_trust(hook, payload, None)
    }

    fn run_with_trust(&self, hook: &str, payload: Value, trust: Option<&str>) -> Value {
        let mut command = common::rtk_command();
        command
            .args(["hook", hook])
            .current_dir(&self.project)
            .env("HOME", &self.home)
            .env("FACTORY_HOME_OVERRIDE", &self.factory_home)
            .env("CLAUDE_CONFIG_DIR", self.home.join("claude"))
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("RTK_DB_PATH", self.project.join("rtk.db"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // `rtk_command()` starts from an empty environment, so leaving the
        // trust env unset needs no `env_remove`.
        if let Some(trust) = trust {
            command.env("GEMINI_CLI_TRUST_WORKSPACE", trust);
        }
        let mut child = command.spawn().expect("spawn hook");
        child
            .stdin
            .take()
            .expect("hook stdin")
            .write_all(payload.to_string().as_bytes())
            .expect("write hook payload");
        let output = child.wait_with_output().expect("wait hook");
        assert!(
            output.status.success(),
            "hook exited {:?}: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        if stdout.trim().is_empty() {
            // Droid's deny/step-aside protocol is an empty stdout response.
            return Value::Null;
        }
        serde_json::from_str(stdout.trim()).unwrap_or_else(|error| {
            panic!(
                "hook emitted invalid JSON ({error}): stdout={stdout:?}, stderr={:?}",
                String::from_utf8_lossy(&output.stderr)
            )
        })
    }

    #[cfg(unix)]
    fn cursor(&self, command: &str) -> Value {
        self.run(
            "cursor",
            serde_json::json!({
                "tool_name": "Bash",
                "tool_input": {"command": command}
            }),
        )
    }

    fn droid(&self, command: &str) -> Value {
        self.run(
            "droid",
            serde_json::json!({
                "tool_name": "Execute",
                "tool_input": {"command": command}
            }),
        )
    }

    #[cfg(unix)]
    fn gemini(&self, command: &str) -> Value {
        self.run(
            "gemini",
            serde_json::json!({
                "tool_name": "run_shell_command",
                "tool_input": {"command": command}
            }),
        )
    }

    #[cfg(unix)]
    fn gemini_with_trust(&self, command: &str) -> Value {
        self.run_with_trust(
            "gemini",
            serde_json::json!({
                "tool_name": "run_shell_command",
                "tool_input": {"command": command}
            }),
            Some("true"),
        )
    }

    #[cfg(unix)]
    fn cursor_settings(&self) -> PathBuf {
        self.home.join(".cursor/cli-config.json")
    }

    #[cfg(unix)]
    fn gemini_global_settings(&self) -> PathBuf {
        self.home.join(".gemini/settings.json")
    }

    #[cfg(unix)]
    fn gemini_project_settings(&self) -> PathBuf {
        self.project.join(".gemini/settings.json")
    }

    fn droid_settings(&self, scope: &str, file: &str) -> PathBuf {
        let root = match scope {
            "user" => self.factory_home.join(".factory"),
            "project" => self.project.join(".factory"),
            _ => panic!("unknown Droid scope: {scope}"),
        };
        root.join(file)
    }
}

#[test]
fn copilot_cli_rewrite_preserves_vscode_tool_input() {
    let temp = TempDir::new().unwrap();
    // Stop the project-root walk inside the temp dir so permission rules from an
    // ancestor `.claude/settings.json` on the test machine cannot decide the outcome.
    fs::create_dir(temp.path().join(".claude")).unwrap();
    let input = serde_json::json!({
        "tool_name": "run_in_terminal",
        "tool_input": {"command": "git status", "timeout": 5000, "description": "Inspect changes"}
    });
    let mut child = common::rtk_command()
        .args(["hook", "copilot"])
        .current_dir(temp.path())
        .env("HOME", temp.path())
        .env("CLAUDE_CONFIG_DIR", temp.path().join("claude"))
        .env("XDG_CONFIG_HOME", temp.path().join("config"))
        .env("RTK_DB_PATH", temp.path().join("rtk.db"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut expected = input["tool_input"].clone();
    expected["command"] = serde_json::json!("rtk git status");
    assert_eq!(response["hookSpecificOutput"]["updatedInput"], expected);
    assert!(
        response["hookSpecificOutput"]
            .get("permissionDecision")
            .is_none()
    );
}

#[test]
fn codex_status_handles_global_and_local_empty_bom_and_invalid_files() {
    let temp = TempDir::new().unwrap();
    let global = temp.path().join("codex-home");
    let project = temp.path().join("project");
    fs::create_dir_all(&global).unwrap();
    fs::create_dir_all(project.join(".codex")).unwrap();
    let global_path = global.join("hooks.json");
    let local_path = project.join(".codex/hooks.json");
    let show = || {
        let output = common::rtk_command()
            .args(["init", "--codex", "--show"])
            .current_dir(&project)
            .env("HOME", temp.path())
            .env("CODEX_HOME", &global)
            .env("XDG_CONFIG_HOME", temp.path().join("config"))
            .env("RTK_DB_PATH", temp.path().join("rtk.db"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let missing = show();
    for label in ["Global", "Local"] {
        assert!(missing.contains(&format!("[--] {label} hook: not found")));
    }
    for content in ["", "  \n", "\u{feff}"] {
        fs::write(&global_path, content).unwrap();
        fs::write(&local_path, content).unwrap();
        let status = show();
        for label in ["Global", "Local"] {
            assert!(status.contains(&format!(
                "[--] {label} hooks.json exists but RTK hook is not configured"
            )));
        }
        assert!(!status.contains("invalid JSON"));
    }
    let installed = "\u{feff}{\"hooks\":{\"PreToolUse\":[{\"matcher\":\"Bash\",\"hooks\":[{\"type\":\"command\",\"command\":\"rtk hook codex\"}]}]}}";
    fs::write(&global_path, installed).unwrap();
    fs::write(&local_path, installed).unwrap();
    let status = show();
    assert!(status.contains("[ok] Global hook:"));
    assert!(status.contains("[ok] Local hook:"));
    fs::write(&global_path, "{broken").unwrap();
    fs::write(&local_path, "{broken").unwrap();
    let status = show();
    for label in ["Global", "Local"] {
        assert!(status.contains(&format!("[!!] {label} hooks.json is invalid JSON")));
    }
    assert_eq!(fs::read_to_string(&global_path).unwrap(), "{broken");
    assert_eq!(fs::read_to_string(&local_path).unwrap(), "{broken");
}

#[test]
// Cursor's settings live under the home directory, and dirs::home_dir uses the
// Windows Known Folder API, so HOME cannot point the hook at this sandbox there.
#[cfg(unix)]
fn cursor_settings_keep_missing_and_empty_behavior_but_step_aside_on_failures() {
    let sandbox = HookSandbox::new();

    let missing = sandbox.cursor("git status");
    assert_eq!(missing["permission"], "ask");
    assert_eq!(missing["updated_input"]["command"], "rtk git status");

    let settings = sandbox.cursor_settings();
    fs::write(&settings, "  \n").expect("write empty Cursor settings");
    let empty = sandbox.cursor("git status");
    assert_eq!(empty["permission"], "ask");
    assert_eq!(empty["updated_input"]["command"], "rtk git status");

    fs::write(
        &settings,
        r#"{"permissions":{"deny":["Shell(git push *)"],"allow":["Shell(git status)"]}}"#,
    )
    .expect("write valid Cursor settings");
    let valid = sandbox.cursor("git status");
    assert_eq!(valid["permission"], "allow");
    assert_eq!(valid["updated_input"]["command"], "rtk git status");
    assert_eq!(
        sandbox.cursor("git push origin main"),
        serde_json::json!({})
    );

    fs::write(&settings, "{broken").expect("write malformed Cursor settings");
    assert_eq!(sandbox.cursor("git status"), serde_json::json!({}));

    fs::remove_file(&settings).expect("remove Cursor settings");
    fs::create_dir(&settings).expect("make unreadable Cursor settings");
    assert_eq!(sandbox.cursor("git status"), serde_json::json!({}));
}

#[test]
#[cfg(unix)]
fn gemini_global_settings_fail_closed_on_read_and_parse_errors() {
    let sandbox = HookSandbox::new();
    fs::create_dir_all(
        sandbox
            .gemini_global_settings()
            .parent()
            .expect("Gemini global settings parent"),
    )
    .expect("create Gemini global settings directory");
    fs::create_dir_all(
        sandbox
            .gemini_project_settings()
            .parent()
            .expect("Gemini project settings parent"),
    )
    .expect("create Gemini project settings directory");

    fs::write(
        sandbox.gemini_project_settings(),
        r#"{"tools":{"allowed":["run_shell_command(git push)"]}}"#,
    )
    .expect("write project Gemini settings");

    let global = sandbox.gemini_global_settings();
    fs::write(&global, r#"{"security":{"folderTrust":{"enabled":true}}}"#)
        .expect("write valid global Gemini settings");
    let valid = sandbox.gemini("git push origin main");
    assert_eq!(valid["decision"], "ask_user");
    assert_eq!(
        valid["hookSpecificOutput"]["tool_input"]["command"],
        "rtk git push origin main"
    );
    // The trust env trusts the workspace despite folderTrust, so the project
    // file's allow applies.
    let valid_with_trust = sandbox.gemini_with_trust("git push origin main");
    assert_eq!(valid_with_trust["decision"], "allow");
    assert_eq!(
        valid_with_trust["hookSpecificOutput"]["tool_input"]["command"],
        "rtk git push origin main"
    );

    fs::write(&global, r#"{"security":{"folderTrust":{"enabled":true},}}"#)
        .expect("write malformed global Gemini settings");
    let malformed = sandbox.gemini("git push origin main");
    assert_eq!(malformed["decision"], "ask_user");
    assert_eq!(
        malformed["hookSpecificOutput"]["tool_input"]["command"],
        "rtk git push origin main"
    );
    // With the trust env, the global file cannot change the trust outcome, so
    // an unparseable one does not drop the project's rules either.
    let malformed_with_trust = sandbox.gemini_with_trust("git push origin main");
    assert_eq!(malformed_with_trust["decision"], "allow");
    assert_eq!(
        malformed_with_trust["hookSpecificOutput"]["tool_input"]["command"],
        "rtk git push origin main"
    );

    fs::remove_file(&global).expect("remove global Gemini settings");
    let missing = sandbox.gemini("git push origin main");
    assert_eq!(missing["decision"], "allow");

    fs::write(&global, "\n").expect("write empty global Gemini settings");
    let empty = sandbox.gemini("git push origin main");
    assert_eq!(empty["decision"], "allow");

    fs::remove_file(&global).expect("remove empty global Gemini settings");
    fs::create_dir(&global).expect("make global Gemini settings unreadable");
    let unreadable = sandbox.gemini("git push origin main");
    assert_eq!(unreadable["decision"], "ask_user");
    assert_eq!(
        unreadable["hookSpecificOutput"]["tool_input"]["command"],
        "rtk git push origin main"
    );
    let unreadable_with_trust = sandbox.gemini_with_trust("git push origin main");
    assert_eq!(unreadable_with_trust["decision"], "allow");
    assert_eq!(
        unreadable_with_trust["hookSpecificOutput"]["tool_input"]["command"],
        "rtk git push origin main"
    );
    fs::remove_dir(&global).expect("remove unreadable global Gemini settings");
}

#[test]
fn droid_settings_honor_all_scopes_and_step_aside_on_failures() {
    let sandbox = HookSandbox::new();

    let missing = sandbox.droid("git status");
    assert_eq!(
        missing["hookSpecificOutput"]["updatedInput"]["command"],
        "rtk git status"
    );

    for scope in ["user", "project"] {
        for file in ["settings.json", "settings.local.json"] {
            fs::write(sandbox.droid_settings(scope, file), "\n")
                .expect("write empty Droid settings");
        }
    }
    let empty = sandbox.droid("git status");
    assert_eq!(
        empty["hookSpecificOutput"]["updatedInput"]["command"],
        "rtk git status"
    );

    let valid_scopes = [
        (
            "user",
            "settings.json",
            r#"{"commandDenylist":["git status"]}"#,
            "git status",
        ),
        (
            "user",
            "settings.local.json",
            r#"{"commandBlocklist":["cargo test"]}"#,
            "cargo test",
        ),
        (
            "project",
            "settings.json",
            r#"{"commandDenylist":["ls"]}"#,
            "ls",
        ),
        (
            "project",
            "settings.local.json",
            r#"{"commandBlocklist":["pwd"]}"#,
            "pwd",
        ),
    ];
    for (scope, file, content, command) in valid_scopes {
        fs::write(sandbox.droid_settings(scope, file), content)
            .expect("write valid Droid settings");
        assert!(sandbox.droid(command).is_null());
    }

    let rewritable = sandbox.droid("git diff");
    assert_eq!(
        rewritable["hookSpecificOutput"]["updatedInput"]["command"],
        "rtk git diff"
    );

    for (scope, file, content, _) in valid_scopes {
        let settings = sandbox.droid_settings(scope, file);
        fs::write(&settings, "{broken").expect("write malformed Droid settings");
        assert!(sandbox.droid("git diff").is_null());
        fs::write(&settings, content).expect("restore valid Droid settings");
    }

    for (scope, file, content, _) in valid_scopes {
        let settings = sandbox.droid_settings(scope, file);
        fs::remove_file(&settings).expect("remove Droid settings");
        fs::create_dir(&settings).expect("make unreadable Droid settings");
        assert!(sandbox.droid("git diff").is_null());
        fs::remove_dir(&settings).expect("remove unreadable Droid settings");
        fs::write(&settings, content).expect("restore valid Droid settings");
    }
}

#[cfg(unix)]
#[test]
fn absolute_head_tail_keep_precedence_over_custom_filters() {
    let project = common::tempdir();
    let filters = project.path().join(".rtk");
    fs::create_dir(&filters).unwrap();
    fs::write(
        filters.join("filters.toml"),
        r"schema_version = 1
[filters.read_window]
match_command = '^(head|tail)\s+-c\s'
head_lines = 1
[filters.control]
match_command = '^local-read README\.md$'
head_lines = 1
",
    )
    .unwrap();

    let rtk = || {
        let mut cmd = common::rtk_command();
        cmd.current_dir(project.path());
        cmd
    };
    let trust = rtk().args(["trust", "--yes"]).output().unwrap();
    assert!(trust.status.success(), "{trust:?}");

    let control = rtk()
        .args(["rewrite", "local-read README.md"])
        .output()
        .unwrap();
    assert_eq!(control.stdout, b"rtk local-read README.md");

    for cmd in [
        "/usr/bin/tail -c 5 README.md",
        "/usr/bin/head -c 5 README.md",
    ] {
        let output = rtk().args(["rewrite", cmd]).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{cmd}: {output:?}");
        assert!(output.stdout.is_empty(), "{cmd}: {output:?}");
    }
}
