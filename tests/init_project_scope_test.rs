//! A project `rtk init` installs the Claude Code hook in the project's personal
//! settings file, keeps that file out of commits the way Claude Code does, and
//! `rtk init --uninstall` takes it out again.

use std::path::Path;
use std::process::{Output, Stdio};

mod common;

const PATTERN: &str = "**/.claude/settings.local.json";

fn init(dir: &Path, home: &Path, args: &[&str]) -> Output {
    common::rtk_command()
        .arg("init")
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("XDG_DATA_HOME", home.join(".local").join("share"))
        .env("RTK_INIT_PROJECTS", record(home))
        .env("RTK_TELEMETRY_DISABLED", "1")
        .stdin(Stdio::null())
        .output()
        .expect("run rtk init")
}

fn local_settings(dir: &Path) -> String {
    std::fs::read_to_string(dir.join(".claude").join("settings.local.json")).unwrap_or_default()
}

fn excludes(home: &Path) -> String {
    std::fs::read_to_string(home.join(".config").join("git").join("ignore")).unwrap_or_default()
}

fn untracked(repo: &Path, home: &Path) -> String {
    let mut git = common::native_command("git");
    common::isolate_git(&mut git);
    let out = git
        .args(["status", "--porcelain", "--untracked-files=all"])
        .current_dir(repo)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .output()
        .expect("run git status");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn project_init_installs_the_hook_in_the_personal_file_and_keeps_it_out_of_commits() {
    let repo = common::temp_git_repo();
    let home = common::tempdir();
    for _ in 0..2 {
        let out = init(repo.path(), home.path(), &[]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(
        local_settings(repo.path()).contains("rtk hook claude"),
        "{}",
        local_settings(repo.path())
    );
    assert!(!home.path().join(".claude").join("settings.json").exists());
    assert_eq!(excludes(home.path()).matches(PATTERN).count(), 1);
    let status = untracked(repo.path(), home.path());
    assert!(!status.contains("settings.local.json"), "{status}");
}

#[test]
fn a_file_the_repository_already_ignores_adds_nothing_to_the_global_excludes() {
    let repo = common::temp_git_repo();
    let home = common::tempdir();
    std::fs::write(
        repo.path().join(".gitignore"),
        ".claude/settings.local.json\n",
    )
    .expect("write .gitignore");
    let out = init(repo.path(), home.path(), &[]);
    assert!(out.status.success());
    assert!(local_settings(repo.path()).contains("rtk hook claude"));
    assert_eq!(excludes(home.path()), "");
}

#[test]
fn outside_a_repository_the_hook_is_installed_and_no_excludes_file_is_written() {
    let dir = common::tempdir();
    let home = common::tempdir();
    let out = init(dir.path(), home.path(), &[]);
    assert!(out.status.success());
    assert!(local_settings(dir.path()).contains("rtk hook claude"));
    assert_eq!(excludes(home.path()), "");
}

#[test]
fn project_uninstall_removes_what_project_init_wrote() {
    let repo = common::temp_git_repo();
    let home = common::tempdir();
    assert!(init(repo.path(), home.path(), &[]).status.success());
    let out = init(repo.path(), home.path(), &["--uninstall"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("RTK uninstalled from this project"),
        "{stdout}"
    );
    assert!(!local_settings(repo.path()).contains("rtk hook claude"));
    let claude_md = std::fs::read_to_string(repo.path().join("CLAUDE.md")).unwrap_or_default();
    assert!(!claude_md.contains("rtk-instructions"), "{claude_md}");
}

#[test]
fn the_backup_of_a_personal_settings_file_stays_out_of_the_project() {
    let repo = common::temp_git_repo();
    let home = common::tempdir();
    let claude = repo.path().join(".claude");
    std::fs::create_dir_all(&claude).expect("create .claude");
    std::fs::write(
        claude.join("settings.local.json"),
        r#"{"permissions":{"allow":["Bash(ls:*)"]}}"#,
    )
    .expect("write settings.local.json");
    for args in [&[][..], &["--uninstall"][..]] {
        let out = init(repo.path(), home.path(), args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let left: Vec<String> = std::fs::read_dir(&claude)
        .expect("read .claude")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left, ["settings.local.json"], "{left:?}");
    assert!(local_settings(repo.path()).contains("Bash(ls:*)"));
    let status = untracked(repo.path(), home.path());
    assert!(!status.contains(".claude"), "{status}");
}

#[test]
fn a_project_run_that_does_not_patch_names_the_personal_file() {
    let repo = common::temp_git_repo();
    let home = common::tempdir();
    let out = init(repo.path(), home.path(), &["--no-patch"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("settings.local.json"), "{stdout}");
    assert!(!stdout.contains(".claude/settings.json"), "{stdout}");
}

#[test]
fn show_reports_the_project_hook() {
    let repo = common::temp_git_repo();
    let home = common::tempdir();
    assert!(init(repo.path(), home.path(), &[]).status.success());
    let out = init(repo.path(), home.path(), &["--show"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("This project") && stdout.contains("RTK hook configured"),
        "{stdout}"
    );
}

#[test]
fn a_project_opencode_uninstall_is_refused_and_keeps_the_project_hook() {
    let repo = common::temp_git_repo();
    let home = common::tempdir();
    assert!(init(repo.path(), home.path(), &[]).status.success());
    let out = init(repo.path(), home.path(), &["--opencode", "--uninstall"]);
    assert!(!out.status.success());
    assert!(local_settings(repo.path()).contains("rtk hook claude"));
}

fn git_in(repo: &Path, home: &Path, args: &[&str]) {
    let mut git = common::native_command("git");
    common::isolate_git(&mut git);
    let out = git
        .args(args)
        .current_dir(repo)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_with_git_config(dir: &Path, home: &Path, config: &str) -> Output {
    let file = home.join("gitconfig");
    std::fs::write(&file, config).expect("write gitconfig");
    common::rtk_command()
        .arg("init")
        .current_dir(dir)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("XDG_DATA_HOME", home.join(".local").join("share"))
        .env("RTK_INIT_PROJECTS", record(home))
        .env("RTK_TELEMETRY_DISABLED", "1")
        .env("GIT_CONFIG_GLOBAL", &file)
        .stdin(Stdio::null())
        .output()
        .expect("run rtk init")
}

const KEPT_OUT: &str = "so git leaves this personal file out of your commits";

#[test]
fn an_unusable_personal_settings_file_is_reported_and_init_still_succeeds() {
    for (name, content) in [
        ("malformed", "{ not json"),
        ("jsonc", "{\n  // a comment\n  \"permissions\": {},\n}\n"),
    ] {
        let repo = common::temp_git_repo();
        let home = common::tempdir();
        let claude = repo.path().join(".claude");
        std::fs::create_dir_all(&claude).expect("create .claude");
        std::fs::write(claude.join("settings.local.json"), content).expect("write settings");
        let out = init(repo.path(), home.path(), &[]);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{name}: {text}");
        assert!(text.contains("MANUAL STEP"), "{name}: {text}");
        assert_eq!(
            std::fs::read_to_string(claude.join("settings.local.json")).expect("read"),
            content,
            "{name}"
        );
        assert!(repo.path().join("CLAUDE.md").is_file(), "{name}");
    }

    let repo = common::temp_git_repo();
    let home = common::tempdir();
    std::fs::write(repo.path().join(".claude"), "").expect("write .claude file");
    let out = init(repo.path(), home.path(), &[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn a_read_only_claude_folder_is_reported_and_init_still_succeeds() {
    use std::os::unix::fs::PermissionsExt;
    let repo = common::temp_git_repo();
    let home = common::tempdir();
    let claude = repo.path().join(".claude");
    std::fs::create_dir_all(&claude).expect("create .claude");
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o555)).expect("chmod");
    let out = init(repo.path(), home.path(), &[]);
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_hook_the_global_settings_already_run_is_not_added_to_the_project() {
    for command in [
        "rtk hook claude",
        "/opt/homebrew/bin/rtk hook claude",
        "rtk.exe hook claude",
        "/Users/x/.claude/hooks/rtk-rewrite.sh",
    ] {
        let repo = common::temp_git_repo();
        let home = common::tempdir();
        let global = home.path().join(".claude");
        std::fs::create_dir_all(&global).expect("create global .claude");
        std::fs::write(
            global.join("settings.json"),
            serde_json::json!({"hooks": {"PreToolUse": [{
                "matcher": "Bash",
                "hooks": [{"type": "command", "command": command}]
            }]}})
            .to_string(),
        )
        .expect("write global settings");
        let out = init(repo.path(), home.path(), &[]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{command}: {stdout}");
        assert!(
            !local_settings(repo.path()).contains("rtk hook claude"),
            "{command}: {}",
            local_settings(repo.path())
        );
        assert!(
            stdout.contains("registered globally"),
            "{command}: {stdout}"
        );
    }
}

#[test]
fn the_global_uninstall_also_removes_the_hook_of_each_project_init_set_up() {
    let repo = common::temp_git_repo();
    let home = common::tempdir();
    assert!(init(repo.path(), home.path(), &[]).status.success());
    assert!(local_settings(repo.path()).contains("rtk hook claude"));
    let out = init(home.path(), home.path(), &["-g", "--uninstall"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !local_settings(repo.path()).contains("rtk hook claude"),
        "{stdout}\n{}",
        local_settings(repo.path())
    );
    let resolved = std::fs::canonicalize(repo.path()).expect("resolve the repository path");
    let resolved = resolved.to_string_lossy();
    let shown = [repo.path(), Path::new(resolved.trim_start_matches(r"\\?\"))].map(|dir| {
        dir.join(".claude")
            .join("settings.local.json")
            .display()
            .to_string()
    });
    assert!(shown.iter().any(|path| stdout.contains(path)), "{stdout}");
}

#[test]
fn the_global_uninstall_takes_rtk_out_of_project_settings_files_and_deletes_none() {
    let created = common::temp_git_repo();
    let shared = common::temp_git_repo();
    let home = common::tempdir();
    let mine = r#"{"permissions":{"allow":["Bash(ls:*)"]}}"#;
    std::fs::create_dir_all(shared.path().join(".claude")).expect("create .claude");
    std::fs::write(
        shared.path().join(".claude").join("settings.local.json"),
        mine,
    )
    .expect("write settings");
    assert!(init(created.path(), home.path(), &[]).status.success());
    assert!(init(shared.path(), home.path(), &[]).status.success());
    assert!(local_settings(shared.path()).contains("rtk hook claude"));
    let out = init(home.path(), home.path(), &["-g", "--uninstall"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let emptied = created.path().join(".claude").join("settings.local.json");
    assert!(emptied.is_file());
    assert!(!local_settings(created.path()).contains("rtk hook claude"));
    let left = local_settings(shared.path());
    assert!(left.contains("Bash(ls:*)"), "{left}");
    assert!(!left.contains("rtk hook claude"), "{left}");
}

#[test]
fn project_uninstall_takes_rtk_out_and_deletes_no_file() {
    let repo = common::temp_git_repo();
    let home = common::tempdir();
    assert!(init(repo.path(), home.path(), &[]).status.success());
    assert!(repo.path().join("CLAUDE.md").is_file());
    let out = init(repo.path(), home.path(), &["--uninstall"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let claude_md = std::fs::read_to_string(repo.path().join("CLAUDE.md")).expect("CLAUDE.md");
    assert!(!claude_md.contains("RTK"), "{claude_md}");
    assert!(
        repo.path()
            .join(".claude")
            .join("settings.local.json")
            .is_file()
    );
    assert!(!local_settings(repo.path()).contains("rtk hook claude"));

    let repo = common::temp_git_repo();
    std::fs::write(repo.path().join("CLAUDE.md"), "# Mine\n").expect("write CLAUDE.md");
    assert!(init(repo.path(), home.path(), &[]).status.success());
    assert!(
        init(repo.path(), home.path(), &["--uninstall"])
            .status
            .success()
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("CLAUDE.md"))
            .expect("read")
            .trim(),
        "# Mine"
    );
}

fn commit_all(repo: &Path, home: &Path, paths: &[&str]) {
    let mut add = vec!["add", "-f", "--"];
    add.extend_from_slice(paths);
    git_in(repo, home, &add);
    git_in(
        repo,
        home,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "team files",
        ],
    );
}

#[test]
fn uninstall_takes_rtk_out_of_tracked_files_keeps_them_and_says_git_tracks_them() {
    let repo = common::temp_git_repo();
    let home = common::tempdir();
    assert!(init(repo.path(), home.path(), &[]).status.success());
    commit_all(
        repo.path(),
        home.path(),
        &[".claude/settings.local.json", "CLAUDE.md"],
    );
    let settings = repo.path().join(".claude").join("settings.local.json");

    let out = init(repo.path(), home.path(), &["-g", "--uninstall"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(settings.is_file(), "{stdout}");
    assert!(!local_settings(repo.path()).contains("rtk hook claude"));
    assert!(stdout.contains("git tracks this file"), "{stdout}");

    git_in(repo.path(), home.path(), &["checkout", "-q", "--", "."]);
    let out = init(repo.path(), home.path(), &["--uninstall"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(settings.is_file(), "{stdout}");
    assert!(repo.path().join("CLAUDE.md").is_file(), "{stdout}");
    assert!(!local_settings(repo.path()).contains("rtk hook claude"));
    assert!(stdout.contains("git tracks this file"), "{stdout}");
}

fn record(home: &Path) -> std::path::PathBuf {
    let data = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/rtk")
    } else {
        home.join(".local/share/rtk")
    };
    data.join("init-projects.json")
}

#[cfg(unix)]
#[test]
fn projects_set_up_at_the_same_time_are_all_cleaned_by_the_global_uninstall() {
    let home = common::tempdir();
    let repos: Vec<tempfile::TempDir> = (0..6).map(|_| common::temp_git_repo()).collect();
    std::thread::scope(|scope| {
        for repo in &repos {
            let home = home.path();
            scope.spawn(move || assert!(init(repo.path(), home, &[]).status.success()));
        }
    });
    let out = init(home.path(), home.path(), &["-g", "--uninstall"]);
    assert!(out.status.success());
    for repo in &repos {
        assert!(
            !local_settings(repo.path()).contains("rtk hook claude"),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
    assert!(!record(home.path()).exists());
}

#[cfg(unix)]
#[test]
fn an_unreadable_project_record_is_neither_overwritten_nor_deleted() {
    let repo = common::temp_git_repo();
    let home = common::tempdir();
    let record = record(home.path());
    std::fs::create_dir_all(record.parent().expect("data dir")).expect("data dir");
    let broken = "[ \"/somewhere/else\", oops";
    std::fs::write(&record, broken).expect("write record");

    let out = init(repo.path(), home.path(), &[]);
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("could not be read"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(std::fs::read_to_string(&record).expect("record"), broken);

    let out = init(home.path(), home.path(), &["-g", "--uninstall"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("could not be read"));
    assert_eq!(std::fs::read_to_string(&record).expect("record"), broken);
}

#[test]
fn a_repository_that_un_ignores_the_personal_file_is_not_told_it_is_kept_out() {
    let repo = common::temp_git_repo();
    let home = common::tempdir();
    std::fs::write(
        repo.path().join(".gitignore"),
        "!.claude/settings.local.json\n",
    )
    .expect("write .gitignore");
    let out = init(repo.path(), home.path(), &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(!stdout.contains(KEPT_OUT), "{stdout}");
    assert!(stdout.contains("still lets git see it"), "{stdout}");
    assert!(
        untracked(repo.path(), home.path()).contains(".claude/settings.local.json"),
        "{stdout}"
    );
}

#[test]
fn a_tracked_personal_file_is_not_called_out_of_commits() {
    let repo = common::temp_git_repo();
    let home = common::tempdir();
    let claude = repo.path().join(".claude");
    std::fs::create_dir_all(&claude).expect("create .claude");
    std::fs::write(claude.join("settings.local.json"), "{}").expect("write settings");
    git_in(
        repo.path(),
        home.path(),
        &["add", "-f", ".claude/settings.local.json"],
    );
    git_in(
        repo.path(),
        home.path(),
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "track",
        ],
    );
    let out = init(repo.path(), home.path(), &[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(!stdout.contains(KEPT_OUT), "{stdout}");
    assert!(stdout.contains("git rm --cached"), "{stdout}");
    assert_eq!(excludes(home.path()), "");
}

#[test]
fn an_excludes_file_git_does_not_read_is_left_alone() {
    for (value, by_hand) in [("myignore", true), ("~nosuchuser-rtk-test/ignore", false)] {
        let repo = common::temp_git_repo();
        let home = common::tempdir();
        let out = init_with_git_config(
            repo.path(),
            home.path(),
            &format!("[core]\n\texcludesFile = {value}\n"),
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{value}: {stdout}");
        assert!(!stdout.contains(KEPT_OUT), "{value}: {stdout}");
        assert_eq!(stdout.contains(PATTERN), by_hand, "{value}: {stdout}");
        assert_eq!(excludes(home.path()), "", "{value}");
        assert!(!repo.path().join("myignore").exists(), "{value}");
    }
}

#[test]
fn a_home_relative_excludes_file_gets_the_pattern() {
    let repo = common::temp_git_repo();
    let home = common::tempdir();
    let out = init_with_git_config(
        repo.path(),
        home.path(),
        "[core]\n\texcludesFile = ~/my-ignore\n",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(stdout.contains(KEPT_OUT), "{stdout}");
    let written = std::fs::read_to_string(home.path().join("my-ignore")).unwrap_or_default();
    assert!(written.contains(PATTERN), "{written}");
    assert_eq!(excludes(home.path()), "");
}

#[cfg(all(unix, feature = "engine"))]
#[test]
fn the_global_uninstall_removes_a_dependency_key_init_set_in_a_project() {
    let repo = common::temp_git_repo();
    let home = common::tempdir();
    assert!(init(repo.path(), home.path(), &[]).status.success());
    let data = if cfg!(target_os = "macos") {
        home.path().join("Library/Application Support/rtk")
    } else {
        home.path().join(".local/share/rtk")
    };
    let dir = data.join("dependencies/svc");
    std::fs::create_dir_all(&dir).expect("dependency dir");
    std::fs::write(
        dir.join(".rtk-dependency.json"),
        r#"{"name":"svc","fingerprint":"x","key_envs":["SVC_TOKEN"]}"#,
    )
    .expect("marker");
    let settings = repo.path().join(".claude").join("settings.local.json");
    let mut root: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings).expect("read")).expect("json");
    root["env"] = serde_json::json!({"SVC_TOKEN": "local", "MINE": "x"});
    std::fs::write(&settings, root.to_string()).expect("write");

    let out = common::rtk_command()
        .args(["init", "-g", "--uninstall"])
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("XDG_DATA_HOME", home.path().join(".local").join("share"))
        .env("RTK_INIT_PROJECTS", record(home.path()))
        .env("CLAUDE_CONFIG_DIR", home.path().join(".claude"))
        .env("RTK_TELEMETRY_DISABLED", "1")
        .stdin(Stdio::null())
        .output()
        .expect("run rtk");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    let left = std::fs::read_to_string(&settings).expect("read");
    assert!(!left.contains("SVC_TOKEN"), "{left}");
    assert!(left.contains("MINE"), "{left}");
    assert!(!left.contains("rtk hook claude"), "{left}");
}

#[test]
fn project_uninstall_cleans_claude_md_when_the_settings_file_cannot_be_read() {
    let repo = common::temp_git_repo();
    let home = common::tempdir();
    let claude = repo.path().join(".claude");
    std::fs::create_dir_all(&claude).expect("create .claude");
    let jsonc = "{\n  // mine\n  \"permissions\": {}\n}\n";
    std::fs::write(claude.join("settings.local.json"), jsonc).expect("write settings");
    assert!(
        init(repo.path(), home.path(), &["--agent", "claude"])
            .status
            .success()
    );
    assert!(
        std::fs::read_to_string(repo.path().join("CLAUDE.md"))
            .expect("CLAUDE.md")
            .contains("rtk-instructions")
    );

    let out = init(repo.path(), home.path(), &["--uninstall"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("was not cleaned"), "{stderr}");
    assert!(
        !std::fs::read_to_string(repo.path().join("CLAUDE.md"))
            .expect("CLAUDE.md kept")
            .contains("rtk-instructions")
    );
    assert_eq!(
        std::fs::read_to_string(claude.join("settings.local.json")).expect("settings"),
        jsonc
    );
}

#[cfg(unix)]
#[test]
fn init_and_uninstall_never_run_the_repositorys_fsmonitor_command() {
    let repo = common::temp_git_repo();
    let home = common::tempdir();
    let marker = home.path().join("fsmonitor-ran");
    git_in(
        repo.path(),
        home.path(),
        &[
            "config",
            "core.fsmonitor",
            &format!("touch '{}'", marker.display()),
        ],
    );
    assert!(init(repo.path(), home.path(), &[]).status.success());
    commit_all(
        repo.path(),
        home.path(),
        &[".claude/settings.local.json", "CLAUDE.md"],
    );
    let _ = std::fs::remove_file(&marker);
    assert!(init(repo.path(), home.path(), &[]).status.success());
    assert!(
        init(repo.path(), home.path(), &["--uninstall"])
            .status
            .success()
    );
    assert!(!marker.exists());
    git_in(repo.path(), home.path(), &["checkout", "-q", "--", "."]);
    let _ = std::fs::remove_file(&marker);
    assert!(
        init(repo.path(), home.path(), &["-g", "--uninstall"])
            .status
            .success()
    );
    assert!(!marker.exists());
}

#[test]
fn agent_uninstall_keeps_each_instructions_file_and_says_git_tracks_it() {
    for (agent, file) in [
        ("cline", ".clinerules"),
        ("kilocode", ".kilocode/rules/rtk-rules.md"),
        ("kimi", "AGENTS.md"),
    ] {
        let repo = common::temp_git_repo();
        let home = common::tempdir();
        let out = init(repo.path(), home.path(), &["--agent", agent]);
        assert!(out.status.success(), "{agent}: {out:?}");
        let path = repo.path().join(file);
        assert!(path.is_file(), "{agent}: {file} was not written");
        commit_all(repo.path(), home.path(), &[file]);

        let out = init(repo.path(), home.path(), &["--agent", agent, "--uninstall"]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{agent}: {stdout}");
        assert!(path.is_file(), "{agent}: {file} was deleted\n{stdout}");
        let left = std::fs::read_to_string(&path).expect("read the kept file");
        assert!(!left.to_lowercase().contains("rtk"), "{agent}: {left}");
        assert!(stdout.contains("git tracks this file"), "{agent}: {stdout}");
    }
}

#[test]
fn global_agent_uninstall_keeps_the_rules_file_in_the_current_folder() {
    let dir = common::tempdir();
    let home = common::tempdir();
    for agent in ["windsurf", "cline"] {
        assert!(
            init(dir.path(), home.path(), &["-g", "--agent", agent])
                .status
                .success()
        );
        let out = init(
            dir.path(),
            home.path(),
            &["-g", "--agent", agent, "--uninstall"],
        );
        assert!(out.status.success(), "{agent}: {out:?}");
    }
    for file in [".windsurfrules", ".clinerules"] {
        let path = dir.path().join(file);
        assert!(path.is_file(), "{file} was deleted");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "", "{file}");
    }
}
