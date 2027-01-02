//! `rtk init --show` reports GitHub Copilot status across project-scoped
//! (`.github/`) and global/user-scoped (`$COPILOT_HOME` or `~/.copilot/`) installs.
use std::fs;
use std::path::Path;

mod common;

fn run_init(home: &Path, copilot_home: &Path, project: &Path, args: &[&str]) -> String {
    let mut cmd = common::rtk_command();
    cmd.args(["init"]);
    cmd.args(args)
        .current_dir(project)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("COPILOT_HOME", copilot_home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("RTK_DB_PATH", home.join("rtk.db"));
    let output = cmd.output().expect("run rtk init");
    assert!(
        output.status.success(),
        "rtk init {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf-8 stdout")
}

#[test]
fn show_reports_copilot_uninstalled_across_all_flag_combinations() {
    let temp = common::tempdir();
    let home = temp.path().join("home");
    let copilot_home = temp.path().join("copilot-home");
    let project = temp.path().join("project");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&project).unwrap();

    for args in [&["--show"][..], &["--show", "-g"][..]] {
        let out = run_init(&home, &copilot_home, &project, args);
        assert!(
            out.contains("[--] Copilot (global): not found"),
            "{args:?}:\n{out}"
        );
        assert!(
            out.contains("[--] Copilot (local): not found"),
            "{args:?}:\n{out}"
        );
    }

    for args in [
        &["--show", "--copilot"][..],
        &["--show", "-g", "--copilot"][..],
    ] {
        let out = run_init(&home, &copilot_home, &project, args);
        assert!(
            out.contains("rtk Configuration (GitHub Copilot):"),
            "{args:?}:\n{out}"
        );
        assert!(
            out.contains("[--] Global hook: not found"),
            "{args:?}:\n{out}"
        );
        assert!(
            out.contains("[--] Global instructions: not found"),
            "{args:?}:\n{out}"
        );
        assert!(
            out.contains("[--] Local hook: not found"),
            "{args:?}:\n{out}"
        );
        assert!(
            out.contains("[--] Local instructions: not found"),
            "{args:?}:\n{out}"
        );
    }
}

#[test]
fn show_reports_project_scoped_copilot_install() {
    let temp = common::tempdir();
    let home = temp.path().join("home");
    let copilot_home = temp.path().join("copilot-home");
    let project = temp.path().join("project");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&project).unwrap();

    run_init(&home, &copilot_home, &project, &["--copilot"]);

    let show = run_init(&home, &copilot_home, &project, &["--show"]);
    assert!(show.contains("[--] Copilot (global): not found"), "{show}");
    assert!(
        show.contains("[ok] Copilot (local): hook + instructions configured"),
        "{show}"
    );

    let show_copilot = run_init(&home, &copilot_home, &project, &["--show", "--copilot"]);
    assert!(
        show_copilot.contains("[--] Global hook: not found"),
        "{show_copilot}"
    );
    assert!(
        show_copilot.contains("[ok] Local hook:") && show_copilot.contains("rtk-rewrite.json"),
        "{show_copilot}"
    );
    assert!(
        show_copilot.contains("[ok] Local instructions:")
            && show_copilot.contains("copilot-instructions.md"),
        "{show_copilot}"
    );
}

#[test]
fn show_reports_global_copilot_install_across_show_variants() {
    let temp = common::tempdir();
    let home = temp.path().join("home");
    let copilot_home = temp.path().join("copilot-home");
    let project = temp.path().join("project");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&project).unwrap();

    run_init(&home, &copilot_home, &project, &["-g", "--copilot"]);

    for args in [&["--show"][..], &["--show", "-g"][..]] {
        let out = run_init(&home, &copilot_home, &project, args);
        assert!(
            out.contains("[ok] Copilot (global): hook + instructions configured"),
            "{args:?}:\n{out}"
        );
        assert!(
            out.contains("[--] Copilot (local): not found"),
            "{args:?}:\n{out}"
        );
    }

    for args in [
        &["--show", "--copilot"][..],
        &["--show", "-g", "--copilot"][..],
    ] {
        let out = run_init(&home, &copilot_home, &project, args);
        assert!(
            out.contains("[ok] Global hook:") && out.contains("rtk-rewrite.json"),
            "{args:?}:\n{out}"
        );
        assert!(
            out.contains("[ok] Global instructions:") && out.contains("copilot-instructions.md"),
            "{args:?}:\n{out}"
        );
        assert!(
            out.contains("[--] Local hook: not found"),
            "{args:?}:\n{out}"
        );
        assert!(
            out.contains("[--] Local instructions: not found"),
            "{args:?}:\n{out}"
        );
    }
}

#[test]
fn show_reports_partial_and_outdated_copilot_states() {
    let temp = common::tempdir();
    let home = temp.path().join("home");
    let copilot_home = temp.path().join("copilot-home");
    let project = temp.path().join("project");
    fs::create_dir_all(copilot_home.join("hooks")).unwrap();
    fs::create_dir_all(project.join(".github").join("hooks")).unwrap();
    fs::create_dir_all(&home).unwrap();

    // Global: install current Copilot config, then downgrade only the hook to dual-schema
    run_init(&home, &copilot_home, &project, &["-g", "--copilot"]);
    let dual_schema = r#"{
  "version": 1,
  "hooks": {
    "PreToolUse": [
      { "type": "command", "command": "rtk hook copilot", "cwd": ".", "timeout": 5 }
    ],
    "preToolUse": [
      { "type": "command", "bash": "rtk hook copilot", "powershell": "rtk hook copilot", "cwd": ".", "timeoutSec": 5 }
    ]
  }
}"#;
    fs::write(copilot_home.join("hooks/rtk-rewrite.json"), dual_schema).unwrap();

    // Local: hook missing, instructions outdated (v1)
    fs::write(
        project.join(".github/copilot-instructions.md"),
        "<!-- rtk-instructions v1 -->\n# Old RTK\n<!-- /rtk-instructions -->\n",
    )
    .unwrap();

    let show = run_init(&home, &copilot_home, &project, &["--show"]);
    assert!(
        show.contains("[warn] Copilot (global):") && show.contains("dual-schema"),
        "{show}"
    );
    assert!(
        show.contains("[warn] Copilot (local):")
            && show.contains("hook not found")
            && show.contains("instructions outdated"),
        "{show}"
    );

    let detail = run_init(&home, &copilot_home, &project, &["--show", "--copilot"]);
    assert!(
        detail.contains("[warn] Global hook:") && detail.contains("dual-schema"),
        "{detail}"
    );
    assert!(detail.contains("[ok] Global instructions:"), "{detail}");
    assert!(detail.contains("[--] Local hook: not found"), "{detail}");
    assert!(
        detail.contains("[warn] Local instructions:") && detail.contains("outdated"),
        "{detail}"
    );
}

#[test]
fn show_still_completes_with_unreadable_local_copilot_entries() {
    let temp = common::tempdir();
    let home = temp.path().join("home");
    let copilot_home = temp.path().join("copilot-home");
    let project = temp.path().join("project");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(project.join(".github/hooks/rtk-rewrite.json")).unwrap();
    fs::create_dir_all(project.join(".github/copilot-instructions.md")).unwrap();

    let out = run_init(&home, &copilot_home, &project, &["--show"]);
    assert!(
        out.contains("[warn] Copilot (local):")
            && out.contains("hook unreadable")
            && out.contains("instructions unreadable"),
        "{out}"
    );
    assert!(
        out.contains("Usage:"),
        "default --show must still print Usage: after unreadable .github/ entries:\n{out}"
    );
}
