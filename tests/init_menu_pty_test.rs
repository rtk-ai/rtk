#![cfg(all(unix, feature = "engine"))]

use regex::Regex;
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod common;

const DOWN: &[u8] = b"\x1b[B";
const SPACE: &[u8] = b" ";
const ENTER: &[u8] = b"\r";
const ESCAPE: &[u8] = b"\x1b";
const STAND_IN: &str = "RTK_TEST_STAND_IN_DAEMON";

struct Terminal {
    keys: File,
    screen: Arc<Mutex<Vec<u8>>>,
    child: Child,
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Terminal {
    fn start(mut cmd: Command, cols: u16) -> Self {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("open a pty");
        grantpt(&master).expect("grant the pty");
        unlockpt(&master).expect("unlock the pty");
        let name = ptsname(&master, Vec::new()).expect("name the pty");
        let tty = OpenOptions::new()
            .read(true)
            .write(true)
            .open(OsStr::from_bytes(name.as_bytes()))
            .expect("open the terminal side");
        tcsetwinsize(
            &tty,
            Winsize {
                ws_row: 50,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
        )
        .expect("set the terminal width");
        cmd.stdin(Stdio::from(tty.try_clone().expect("clone tty")))
            .stdout(Stdio::from(tty.try_clone().expect("clone tty")))
            .stderr(Stdio::from(tty));
        let child = cmd.spawn().expect("start rtk");
        drop(cmd);
        let keys = File::from(master);
        let mut reader = keys.try_clone().expect("clone the pty");
        let screen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&screen);
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock().expect("screen").extend_from_slice(&buf[..n]);
            }
        });
        Terminal {
            keys,
            screen,
            child,
        }
    }

    fn text(&self) -> String {
        plain(&String::from_utf8_lossy(
            &self.screen.lock().expect("screen"),
        ))
    }

    fn wait_for(&self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if self.text().contains(needle) {
                std::thread::sleep(Duration::from_millis(300));
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("`{needle}` never appeared:\n{}", self.text());
    }

    fn press(&mut self, keys: &[u8]) {
        self.keys.write_all(keys).expect("press keys");
        self.keys.flush().expect("flush keys");
        std::thread::sleep(Duration::from_millis(150));
    }

    fn finish(mut self) -> (ExitStatus, String) {
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = self.child.try_wait().expect("poll rtk") {
                break status;
            }
            if Instant::now() > deadline {
                let _ = self.child.kill();
                panic!("rtk did not finish:\n{}", self.text());
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        std::thread::sleep(Duration::from_millis(300));
        (status, self.text())
    }
}

fn plain(raw: &str) -> String {
    let escapes = Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]|\x1b\][^\x07]*\x07").expect("regex");
    escapes.replace_all(raw, "").replace("\r\n", "\n")
}

fn home_dirs(home: &Path) -> PathBuf {
    let project = home.join("project");
    std::fs::create_dir_all(&project).expect("project folder");
    project
}

fn init(home: &Path, project: &Path, args: &[&str]) -> Command {
    let mut cmd = common::rtk_command();
    cmd.args(args);
    sandboxed(cmd, home, project)
}

fn sandboxed(mut cmd: Command, home: &Path, project: &Path) -> Command {
    cmd.current_dir(project)
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("RTK_DB_PATH", home.join("rtk.db"))
        .env("RTK_TELEMETRY_DISABLED", "1")
        .env("RTK_ONRAMP_DISABLED", "1")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("TERM", "xterm-256color");
    cmd
}

fn menu_rows(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| line.starts_with("    [") || line.starts_with("  ▶ ["))
        .collect()
}

#[test]
fn the_agent_checklist_moves_with_the_arrows_and_sets_up_only_what_is_ticked() {
    let home = common::tempdir();
    let project = home_dirs(home.path());
    let mut terminal = Terminal::start(init(home.path(), &project, &["init"]), 100);
    terminal.wait_for("Which agents should RTK set up in this project?");
    let first = terminal.text();
    assert!(
        menu_rows(&first)
            .iter()
            .any(|row| row.contains("[x] Claude Code")),
        "nothing detected, so Claude Code starts ticked:\n{first}"
    );
    terminal.press(SPACE);
    for _ in 0..3 {
        terminal.press(DOWN);
    }
    terminal.press(SPACE);
    terminal.press(ENTER);
    let (status, text) = terminal.finish();

    assert!(status.success(), "{text}");
    assert!(text.contains("✓ Cline"), "{text}");
    assert!(project.join(".clinerules").is_file(), "{text}");
    assert!(!project.join("CLAUDE.md").exists(), "{text}");
}

#[test]
fn detected_agents_start_ticked_and_a_ticked_agent_is_set_up_without_a_second_question() {
    let home = common::tempdir();
    let project = home_dirs(home.path());
    std::fs::create_dir_all(home.path().join(".claude")).expect("claude folder");
    std::fs::create_dir_all(home.path().join(".cursor")).expect("cursor folder");
    let mut cmd = init(home.path(), &project, &["init", "-g"]);
    cmd.env("RTK_ONRAMP_DISABLED", "0");
    let mut terminal = Terminal::start(cmd, 120);
    terminal.wait_for("Which agents should RTK set up for your user account?");
    let menu = terminal.text();
    let rows = menu_rows(&menu);
    let row = |label: &str| {
        rows.iter()
            .find(|row| row.contains(label))
            .copied()
            .unwrap_or_else(|| panic!("no {label} row:\n{menu}"))
    };
    assert!(row("Claude Code").contains("[x]"), "{menu}");
    assert!(row("Cursor").contains("[x]"), "{menu}");
    assert!(row("Cursor").contains("detected (~/.cursor)"), "{menu}");
    assert!(row("Codex").contains("[ ]"), "{menu}");
    terminal.press(ENTER);
    terminal.wait_for("Which pipeline should RTK run?");
    terminal.press(ENTER);
    terminal.wait_for("Set up the RTK daemon?");
    terminal.press(b"n");
    terminal.press(ENTER);
    let (status, text) = terminal.finish();

    assert!(status.success(), "{text}");
    assert!(
        !text.contains("[y/N]"),
        "a ticked agent is not asked again:\n{text}"
    );
    assert_eq!(text.matches("Set up the RTK daemon?").count(), 1, "{text}");
    assert!(text.contains("Skipped — enable later"), "{text}");
    let settings = std::fs::read_to_string(home.path().join(".claude/settings.json"))
        .unwrap_or_else(|e| panic!("settings.json: {e}\n{text}"));
    assert!(settings.contains("rtk hook claude"), "{settings}");
    let cursor = std::fs::read_to_string(home.path().join(".cursor/hooks.json"))
        .unwrap_or_else(|e| panic!("hooks.json: {e}\n{text}"));
    assert!(cursor.contains("rtk"), "{cursor}");
}

#[test]
fn in_ci_a_project_init_asks_no_question() {
    for (var, args) in [
        ("CI", &["init", "--agent", "claude"][..]),
        ("CI", &["init"][..]),
        ("GITHUB_ACTIONS", &["init"][..]),
        ("BUILDKITE", &["init"][..]),
    ] {
        let home = common::tempdir();
        let project = home_dirs(home.path());
        let mut cmd = init(home.path(), &project, args);
        cmd.env("RTK_ONRAMP_DISABLED", "0").env(var, "true");
        let (status, text) = Terminal::start(cmd, 120).finish();

        assert!(status.success(), "{var} {args:?}:\n{text}");
        assert!(!text.contains("choice ["), "{var} {args:?}:\n{text}");
        assert!(!text.contains("Set up the RTK daemon"), "{text}");
        assert!(
            project.join(".claude/settings.local.json").is_file(),
            "{text}"
        );
    }
}

#[test]
fn in_ci_enter_at_every_question_changes_no_settings() {
    for args in [&["init", "-g"][..], &["init", "-g", "--gemini"][..]] {
        let home = common::tempdir();
        let project = home_dirs(home.path());
        let mut cmd = init(home.path(), &project, args);
        cmd.env("RTK_ONRAMP_DISABLED", "0").env("CI", "true");
        let mut terminal = Terminal::start(cmd, 120);
        let deadline = Instant::now() + Duration::from_secs(60);
        while terminal.child.try_wait().expect("poll rtk").is_none() {
            assert!(
                Instant::now() < deadline,
                "rtk did not finish:\n{}",
                terminal.text()
            );
            terminal.press(ENTER);
        }
        let text = terminal.text();
        for file in [".claude/settings.json", ".gemini/settings.json"] {
            let written = std::fs::read_to_string(home.path().join(file)).unwrap_or_default();
            assert!(
                !written.contains("rtk hook") && !written.contains("ANTHROPIC_BASE_URL"),
                "{args:?} {file}:\n{text}\n{written}"
            );
        }
    }
}

#[test]
fn in_ci_a_global_init_does_not_offer_the_daemon() {
    let home = common::tempdir();
    let project = home_dirs(home.path());
    let claude = home.path().join(".claude");
    std::fs::create_dir_all(&claude).expect(".claude");
    let hooked = r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"rtk hook claude"}]}]}}"#;
    std::fs::write(claude.join("settings.json"), hooked).expect("settings");
    let mut cmd = init(home.path(), &project, &["init", "-g"]);
    cmd.env("RTK_ONRAMP_DISABLED", "0").env("CI", "true");
    let mut terminal = Terminal::start(cmd, 120);
    let deadline = Instant::now() + Duration::from_secs(60);
    while terminal.child.try_wait().expect("poll rtk").is_none() {
        assert!(
            Instant::now() < deadline,
            "rtk did not finish:\n{}",
            terminal.text()
        );
        terminal.press(ENTER);
    }
    let text = terminal.text();
    assert!(!text.contains("Set up the RTK daemon"), "{text}");
    let written = std::fs::read_to_string(claude.join("settings.json")).expect("settings");
    assert!(!written.contains("ANTHROPIC_BASE_URL"), "{text}\n{written}");
}

#[test]
fn a_project_init_given_an_agent_asks_no_question_in_a_terminal() {
    let home = common::tempdir();
    let project = home_dirs(home.path());
    let mut cmd = init(home.path(), &project, &["init", "--agent", "claude"]);
    cmd.env("RTK_ONRAMP_DISABLED", "0");
    let (status, text) = Terminal::start(cmd, 120).finish();

    assert!(status.success(), "{text}");
    assert!(!text.contains("settings.local.json?"), "{text}");
    assert!(!text.contains("Set up the RTK daemon"), "{text}");
    let settings = std::fs::read_to_string(project.join(".claude/settings.local.json"))
        .unwrap_or_else(|e| panic!("settings.local.json: {e}\n{text}"));
    assert!(settings.contains("rtk hook claude"), "{settings}");
}

#[test]
fn esc_at_the_pipeline_menu_sets_nothing_up() {
    let home = common::tempdir();
    let project = home_dirs(home.path());
    std::fs::create_dir_all(home.path().join(".claude")).expect("claude folder");
    let mut cmd = init(home.path(), &project, &["init", "-g"]);
    cmd.env("RTK_ONRAMP_DISABLED", "0");
    let mut terminal = Terminal::start(cmd, 120);
    terminal.wait_for("Which agents should RTK set up for your user account?");
    terminal.press(ENTER);
    terminal.wait_for("Which pipeline should RTK run?");
    terminal.press(ESCAPE);
    let (status, text) = terminal.finish();

    assert!(!status.success(), "{text}");
    assert!(text.contains("Nothing set up"), "{text}");
    assert!(
        !home.path().join(".claude/settings.json").exists(),
        "{text}"
    );
    assert!(!home.path().join(".claude/RTK.md").exists(), "{text}");
}

#[test]
fn without_claude_code_the_daemon_is_not_offered() {
    let home = common::tempdir();
    let project = home_dirs(home.path());
    std::fs::create_dir_all(home.path().join(".codex")).expect("codex folder");
    let mut cmd = init(home.path(), &project, &["init", "-g"]);
    cmd.env("RTK_ONRAMP_DISABLED", "0")
        .env("RTK_CONFIG_DIR", home.path().join(".config/rtk"));
    let mut terminal = Terminal::start(cmd, 120);
    terminal.wait_for("Which agents should RTK set up for your user account?");
    let menu = terminal.text();
    assert!(
        menu_rows(&menu).iter().any(|row| row.contains("[x] Codex")),
        "{menu}"
    );
    assert!(
        menu_rows(&menu)
            .iter()
            .any(|row| row.contains("[ ] Claude Code")),
        "{menu}"
    );
    terminal.press(ENTER);
    terminal.wait_for("Which pipeline should RTK run?");
    terminal.press(ENTER);
    let (status, text) = terminal.finish();

    assert!(status.success(), "{text}");
    assert!(!text.contains("Set up the RTK daemon"), "{text}");
    assert!(text.contains("--agent claude"), "{text}");
    let pipeline =
        std::fs::read_to_string(home.path().join(".config/rtk/pipeline.toml")).unwrap_or_default();
    assert!(!pipeline.contains("rtk:proxy"), "{pipeline}");
}

#[test]
fn ctrl_c_at_a_menu_also_stops_the_script_that_ran_rtk() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    let home = common::tempdir();
    let project = home_dirs(home.path());
    let rtk = common::rtk_command();
    let mut cmd = Command::new("/bin/sh");
    cmd.env_clear();
    for (key, value) in rtk.get_envs() {
        match value {
            Some(value) => cmd.env(key, value),
            None => cmd.env_remove(key),
        };
    }
    cmd.arg("-c")
        .arg("\"$0\" init; echo after-rtk")
        .arg(rtk.get_program())
        .process_group(0);
    #[allow(unsafe_code)]
    // nosemgrep: unsafe-block -- the shell starts with SIGINT at its default, as in a terminal, even when the test runner inherited it ignored
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            Ok(())
        });
    }
    let mut terminal = Terminal::start(sandboxed(cmd, home.path(), &project), 120);
    terminal.wait_for("Which agents should RTK set up in this project?");
    terminal.press(b"\x03");
    let (status, text) = terminal.finish();

    assert_eq!(status.signal(), Some(2), "{text}");
    assert!(!text.contains("after-rtk"), "{text}");
    assert!(!project.join("CLAUDE.md").exists(), "{text}");
}

#[test]
fn on_a_narrow_terminal_every_menu_row_fits_one_line() {
    let home = common::tempdir();
    let project = home_dirs(home.path());
    std::fs::create_dir_all(home.path().join(".codeium/windsurf")).expect("windsurf folder");
    let mut terminal = Terminal::start(init(home.path(), &project, &["init", "-g"]), 50);
    terminal.wait_for("Which agents should RTK set up for your user account?");
    for _ in 0..8 {
        terminal.press(DOWN);
    }
    terminal.press(ESCAPE);
    let (status, text) = terminal.finish();

    assert_eq!(status.code(), Some(1), "{text}");
    let rows = menu_rows(&text);
    assert!(rows.iter().any(|row| row.contains("Windsurf")), "{text}");
    for row in rows {
        assert!(
            row.chars().count() <= 50,
            "`{row}` is wider than 50:\n{text}"
        );
    }
}

#[test]
fn a_stand_in_daemon_runs_only_when_asked() {
    if std::env::var_os(STAND_IN).is_some() {
        std::thread::sleep(Duration::from_secs(60));
    }
}

#[test]
fn the_full_uninstall_stops_the_rtk_proxy_rtk_downloaded_and_removes_it() {
    let home = common::tempdir();
    let project = home_dirs(home.path());
    let data = if cfg!(target_os = "macos") {
        home.path().join("Library/Application Support")
    } else {
        home.path().join(".local/share")
    };
    let bin = data.join("rtk/bin/rtk-proxy");
    std::fs::create_dir_all(bin.parent().expect("bin folder")).expect("bin folder");
    let exe = std::env::current_exe().expect("the test executable");
    std::os::unix::fs::symlink(exe, &bin).expect("stand-in daemon");
    let mut daemon = common::native_command(bin.to_str().expect("utf-8 path"))
        .args(["--exact", "a_stand_in_daemon_runs_only_when_asked"])
        .env(STAND_IN, "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the stand-in daemon");

    let output = init(home.path(), &project, &["init", "-g", "--uninstall"])
        .stdin(Stdio::null())
        .output()
        .expect("run the uninstall");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut stopped = false;
    while !stopped && Instant::now() < deadline {
        stopped = daemon.try_wait().expect("poll the daemon").is_some();
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = daemon.kill();
    let _ = daemon.wait();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(
        stdout.contains("rtk-proxy downloaded by rtk: stopped the running daemon"),
        "{stdout}"
    );
    assert!(stopped, "the daemon still runs:\n{stdout}");
    assert!(!bin.exists(), "{stdout}");
}
