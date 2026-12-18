//! A `Bash(rtk:*)` allow rule grants every command rtk filters, not just rtk's
//! own subcommands. `rtk init` and `rtk verify` report it; the hook path must
//! stay silent, because its stdout is the protocol with the host.
//!
//! Unix only: the settings path is resolved through `$HOME`.
#![cfg(unix)]

use std::path::Path;
use std::process::Output;

mod common;

const BROAD_RULE: &str = "Bash(rtk:*)";
const WARNING: &str = "allows any command run through rtk";

/// Pins every directory the binary resolves from the environment, so a runner
/// that exports `XDG_*` cannot reach past the temporary home.
fn isolating_env(home: &Path) -> Vec<(String, std::ffi::OsString)> {
    vec![
        ("HOME".into(), home.as_os_str().to_owned()),
        ("RTK_DB_PATH".into(), home.join("rtk.db").into_os_string()),
        (
            "XDG_CONFIG_HOME".into(),
            home.join(".config").into_os_string(),
        ),
        (
            "XDG_DATA_HOME".into(),
            home.join(".local").join("share").into_os_string(),
        ),
    ]
}

/// A home whose Claude settings hold `rules` as allow rules.
fn home_with_allow_rules(rules: &[&str]) -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("tempdir");
    let claude = home.path().join(".claude");
    std::fs::create_dir_all(&claude).expect("claude dir");
    let body = serde_json::json!({ "permissions": { "allow": rules } });
    std::fs::write(claude.join("settings.json"), body.to_string()).expect("settings");
    home
}

/// Runs `rtk <args>` against `home`. `common::rtk_command` already starts the
/// child in an empty project directory of its own, so no `.claude/` from
/// whatever repository the tests run from can add rules.
fn run(home: &Path, args: &[&str]) -> Output {
    common::rtk_command()
        .args(args)
        .envs(isolating_env(home))
        .current_dir(home)
        .output()
        .expect("run rtk")
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn init_and_verify_report_a_broad_allow_rule() {
    for args in [
        vec!["init", "-g"],
        // Gemini is its own flag, and its init branch returns before the
        // shared path: it still has to warn.
        vec!["init", "-g", "--gemini"],
        vec!["verify"],
    ] {
        let home = home_with_allow_rules(&[BROAD_RULE]);
        let stderr = stderr_of(&run(home.path(), &args));
        assert!(
            stderr.contains(BROAD_RULE) && stderr.contains(WARNING),
            "rtk {} must report the broad rule: {stderr}",
            args.join(" ")
        );
    }
}

#[test]
fn a_narrow_allow_rule_is_not_reported() {
    // Claude Code's verdict on `rtk git push origin main` for each spelling
    // below is "refused", so none may be reported.
    for narrow in [
        "Bash(rtk)",
        "Bash(rtk )",
        "Bash(rtk git push)",
        "Bash(rtk git:*)",
        "Bash(rtk*:*)",
        "Bash( rtk:*)",
        "Bash(*:*)",
        "Bash(*rtk)",
        "Bash(* *)",
        "Bash(*)",
    ] {
        let home = home_with_allow_rules(&[narrow]);
        let stderr = stderr_of(&run(home.path(), &["verify"]));
        assert!(
            !stderr.contains(WARNING),
            "{narrow} must not be reported: {stderr}"
        );
    }
}

#[test]
fn init_gates_stay_silent() {
    // `--dry-run`, `--show` and `--uninstall` print a preview or undo state:
    // none of them may carry the allow-rule warning.
    for args in [
        vec!["init", "-g", "--dry-run"],
        vec!["init", "--show"],
        vec!["init", "-g", "--uninstall"],
    ] {
        let home = home_with_allow_rules(&[BROAD_RULE]);
        let stderr = stderr_of(&run(home.path(), &args));
        assert!(
            !stderr.contains(WARNING),
            "rtk {} must stay silent: {stderr}",
            args.join(" ")
        );
    }
}

#[test]
fn a_deny_only_rule_and_an_empty_file_stay_silent() {
    let home = tempfile::tempdir().expect("tempdir");
    let claude = home.path().join(".claude");
    std::fs::create_dir_all(&claude).expect("claude dir");
    let deny_only = serde_json::json!({ "permissions": { "deny": [BROAD_RULE] } });
    std::fs::write(claude.join("settings.json"), deny_only.to_string()).expect("settings");
    let stderr = stderr_of(&run(home.path(), &["verify"]));
    assert!(!stderr.contains(WARNING), "deny rules must stay silent: {stderr}");

    std::fs::write(claude.join("settings.json"), "").expect("empty settings");
    let stderr = stderr_of(&run(home.path(), &["verify"]));
    assert!(
        !stderr.contains("failed to parse permissions"),
        "an empty file is not a parse failure: {stderr}"
    );
}

#[test]
fn the_hook_path_with_a_payload_stays_silent() {
    let home = home_with_allow_rules(&[BROAD_RULE]);
    let out = common::rtk_command()
        .arg("hook")
        .arg("claude")
        .envs(isolating_env(home.path()))
        .current_dir(home.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            child
                .stdin
                .as_mut()
                .expect("stdin")
                .write_all(b"{\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"git status\"}}")?;
            child.wait_with_output()
        })
        .expect("run rtk hook claude");
    let stderr = stderr_of(&out);
    assert!(!stderr.contains(WARNING), "hook path must stay silent: {stderr}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains('{'),
        "hook stdout must stay the host JSON protocol: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn the_hook_path_and_filter_mode_stay_silent() {
    // The hook's stdout is the host protocol, and `verify --filter` runs one
    // filter's tests: neither may carry a settings warning. The same home
    // warns under plain `verify`, so silence here is the feature and not a
    // command that failed before reaching the check.
    let home = home_with_allow_rules(&[BROAD_RULE]);
    assert!(
        stderr_of(&run(home.path(), &["verify"])).contains(WARNING),
        "the positive control must warn, or this test proves nothing"
    );

    for args in [vec!["hook", "claude"], vec!["verify", "--filter", "cargo"]] {
        let out = run(home.path(), &args);
        assert!(
            out.status.success(),
            "rtk {} must exit 0: {}",
            args.join(" "),
            stderr_of(&out)
        );
        assert!(
            !stderr_of(&out).contains(WARNING),
            "rtk {} must stay silent: {}",
            args.join(" "),
            stderr_of(&out)
        );
    }
}

#[test]
fn a_rule_is_reported_once_per_file() {
    let home = home_with_allow_rules(&[BROAD_RULE, BROAD_RULE]);
    let stderr = stderr_of(&run(home.path(), &["verify"]));
    assert_eq!(
        stderr.matches(WARNING).count(),
        1,
        "a repeated rule must warn once: {stderr}"
    );

    // cwd = HOME: the project lookup and the global Claude dir resolve to the
    // same settings file, which must still warn once.
    let home = home_with_allow_rules(&[BROAD_RULE]);
    let stderr = stderr_of(&run(home.path(), &["verify"]));
    assert_eq!(
        stderr.matches(WARNING).count(),
        1,
        "one file reached two ways must warn once: {stderr}"
    );
}
