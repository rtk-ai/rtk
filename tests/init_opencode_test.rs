#![cfg(unix)]
//! `rtk init -g --opencode` installs the Claude Code setup and the OpenCode plugin
//! together, from a home that has neither, and re-running it repairs a missing plugin.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

mod common;

/// `PATH` with an `opencode` stub under `home` ahead of everything else, so
/// `rtk init` never reads the developer's own OpenCode. With `version` the stub
/// prints it; without, it fails, which reads as no OpenCode at all.
fn path_with_opencode(home: &Path, version: Option<&str>) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt;

    // One directory per answer, so a test's own stub survives `rtk(home)`.
    let bin = home.join(format!("opencode-{}", version.unwrap_or("none")));
    std::fs::create_dir_all(&bin).expect("create stub bin");
    let opencode = bin.join("opencode");
    let body = match version {
        Some(v) => format!("#!/bin/sh\necho {v}\n"),
        None => "#!/bin/sh\nexit 1\n".to_string(),
    };
    std::fs::write(&opencode, body).expect("write opencode stub");
    std::fs::set_permissions(&opencode, std::fs::Permissions::from_mode(0o755))
        .expect("make opencode stub executable");
    let mut path = std::ffi::OsString::from(&bin);
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    path
}

/// `opencode` that never exits. `exec` so the sleep is the process init kills.
fn path_with_sleeping_opencode(home: &Path) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt;

    let bin = home.join("opencode-hang");
    std::fs::create_dir_all(&bin).expect("create stub bin");
    let opencode = bin.join("opencode");
    std::fs::write(&opencode, "#!/bin/sh\nexec sleep 60\n").expect("write opencode stub");
    std::fs::set_permissions(&opencode, std::fs::Permissions::from_mode(0o755))
        .expect("make opencode stub executable");
    let mut path = std::ffi::OsString::from(&bin);
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    path
}

/// Run `cmd` to completion, or kill it and panic once `limit` passes.
fn output_within(cmd: &mut Command, limit: Duration) -> std::process::Output {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn rtk");
    let started = Instant::now();
    let status = loop {
        match child.try_wait().expect("wait rtk") {
            Some(status) => break status,
            None if started.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("rtk init did not finish within {limit:?}");
            }
            None => thread::sleep(Duration::from_millis(50)),
        }
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_end(&mut stdout);
    }
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_end(&mut stderr);
    }
    std::process::Output {
        status,
        stdout,
        stderr,
    }
}

/// Runs rtk with `home` as its home, and its configuration, data and history
/// database inside it; its tee spool and recall database stay in scratch. Its
/// `opencode` answers nothing unless a test puts another one first.
fn rtk(home: &Path) -> Command {
    let mut cmd = common::rtk_command();
    cmd.env("HOME", home)
        .env("PATH", path_with_opencode(home, None))
        .env("RTK_DB_PATH", home.join("rtk.db"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local").join("share"))
        .env("LC_ALL", "C")
        .stdin(Stdio::null());
    cmd
}

/// Runs `rtk init <args>`, asserts it succeeded, and returns stdout.
fn init(home: &Path, args: &[&str]) -> String {
    let out = rtk(home).arg("init").args(args).output().unwrap();
    assert!(
        out.status.success(),
        "rtk init {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn plugin(home: &Path) -> std::path::PathBuf {
    home.join(".config")
        .join("opencode")
        .join("plugins")
        .join("rtk.ts")
}

fn claude_hook_registered(home: &Path) -> bool {
    std::fs::read_to_string(home.join(".claude").join("settings.json"))
        .is_ok_and(|settings| settings.contains("rtk hook claude"))
}

#[test]
fn an_old_opencode_gets_no_plugin_and_no_plugin_path_in_any_install_mode() {
    // Every way `--opencode` reaches the plugin step, run twice so the second
    // pass takes the "hook already present" branch.
    let modes: [&[&str]; 4] = [
        &["-g", "--opencode", "--auto-patch"],
        &["-g", "--opencode", "--hook-only", "--auto-patch"],
        &["-g", "--opencode", "--claude-md"],
        &["-g", "--opencode", "--agent", "cursor"],
    ];
    for args in modes {
        let home = tempfile::tempdir().unwrap();
        let path = path_with_opencode(home.path(), Some("1.1.4"));

        for run in 1..=2 {
            let out = rtk(home.path())
                .env("PATH", &path)
                .arg("init")
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                !plugin(home.path()).exists(),
                "{args:?} run {run}: no plugin below the floor"
            );
            assert!(
                stdout.contains("OpenCode 1.1.4 is older than"),
                "{args:?} run {run}: {stdout}"
            );
            for claim in [
                "plugins/rtk.ts",
                "OpenCode plugin installed",
                "Restart Claude Code and OpenCode",
            ] {
                assert!(
                    !stdout.contains(claim),
                    "{args:?} run {run} reports a plugin it did not write ({claim}): {stdout}"
                );
            }
        }
    }
}

#[test]
fn opencode_installs_claude_hook_and_plugin() {
    let home = tempfile::tempdir().unwrap();
    init(home.path(), &["-g", "--opencode", "--auto-patch"]);
    assert!(
        claude_hook_registered(home.path()),
        "--opencode must also register the Claude hook"
    );
    assert!(
        home.path().join(".claude").join("RTK.md").exists(),
        "--opencode must also write RTK.md"
    );
    assert!(plugin(home.path()).exists(), "OpenCode plugin missing");
}

#[test]
fn opencode_hook_only_installs_claude_hook_and_plugin() {
    let home = tempfile::tempdir().unwrap();
    init(
        home.path(),
        &["-g", "--opencode", "--hook-only", "--auto-patch"],
    );
    assert!(
        claude_hook_registered(home.path()),
        "--opencode --hook-only must also register the Claude hook"
    );
    assert!(
        !home.path().join(".claude").join("RTK.md").exists(),
        "--hook-only must not write RTK.md"
    );
    assert!(plugin(home.path()).exists(), "OpenCode plugin missing");
}

#[test]
fn hook_only_without_patching_leaves_no_claude_dir() {
    let home = tempfile::tempdir().unwrap();
    init(home.path(), &["-g", "--hook-only", "--no-patch"]);
    assert!(
        !home.path().join(".claude").exists(),
        "nothing is written under ~/.claude, so it must not be created"
    );
}

#[test]
fn opencode_claude_md_rerun_restores_missing_plugin() {
    let home = tempfile::tempdir().unwrap();
    init(home.path(), &["-g", "--opencode", "--claude-md"]);
    std::fs::remove_file(plugin(home.path())).unwrap();

    // The CLAUDE.md block is unchanged now; the plugin must still come back.
    let stdout = init(home.path(), &["-g", "--opencode", "--claude-md"]);
    assert!(stdout.contains("already up to date"), "{stdout}");
    assert!(
        !stdout.contains("will now use rtk"),
        "an unchanged block stays silent:\n{stdout}"
    );
    assert!(
        plugin(home.path()).exists(),
        "re-running init must restore the OpenCode plugin"
    );
}

#[test]
fn a_hanging_opencode_is_installed_as_if_no_version_was_read() {
    let home = tempfile::tempdir().unwrap();
    let path = path_with_sleeping_opencode(home.path());
    let mut cmd = rtk(home.path());
    cmd.env("PATH", &path).args(["init", "-g", "--opencode"]);
    let out = output_within(&mut cmd, Duration::from_secs(15));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "rtk init failed: {}\n{stdout}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !stdout.contains("older than"),
        "a hung probe must not be reported as an old OpenCode:\n{stdout}"
    );
    assert!(
        plugin(home.path()).exists(),
        "a hung probe reads as no version, so the plugin is installed:\n{stdout}"
    );
}

#[test]
fn opencode_dry_run_names_both_and_writes_nothing() {
    let home = tempfile::tempdir().unwrap();
    let stdout = init(
        home.path(),
        &["-g", "--opencode", "--auto-patch", "--dry-run"],
    );
    assert!(
        stdout.contains("/.claude/settings.json"),
        "dry-run must name the Claude hook patch:\n{stdout}"
    );
    assert!(
        stdout.contains("/opencode/plugins/rtk.ts"),
        "dry-run must name the OpenCode plugin:\n{stdout}"
    );
    // The `opencode` stub `rtk(home)` puts there is the test's, not rtk's.
    let leftovers: Vec<_> = std::fs::read_dir(home.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name != "opencode-none")
        .collect();
    assert!(leftovers.is_empty(), "dry-run wrote: {leftovers:?}");
}
