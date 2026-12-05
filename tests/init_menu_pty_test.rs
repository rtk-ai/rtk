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
    cmd.args(args)
        .current_dir(project)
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
