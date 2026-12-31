//! The CLI spends little on an rtk-proxy that never answers `--version`, and
//! `rtk init -g --uninstall` says so when an rtk-proxy still answers after rtk
//! removed the copy it downloaded.
#![cfg(all(unix, feature = "engine"))]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

mod common;

fn data_dir(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/rtk")
    } else {
        home.join(".local/share/rtk")
    }
}

fn script(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).expect("write script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

fn rtk(home: &Path, bin: &Path, args: &[&str]) -> Command {
    let mut cmd = common::rtk_command();
    let mut paths = vec![bin.to_path_buf()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    cmd.args(args)
        .current_dir(home)
        .env("PATH", std::env::join_paths(paths).expect("test PATH"))
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("RTK_DB_PATH", home.join("rtk.db"))
        .env("RTK_TELEMETRY_DISABLED", "1")
        .env("RTK_PROXY_BIND", "127.0.0.1:59998")
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .stdin(Stdio::null());
    cmd
}

#[test]
fn llm_proxy_status_spends_little_on_an_rtk_proxy_that_never_answers_its_version() {
    let home = common::tempdir();
    let bin = home.path().join("bin");
    script(
        &bin.join("rtk-proxy"),
        "case \"$1\" in --version) exec sleep 30;; esac\nexit 1",
    );
    let timed = |args: &[&str]| {
        let started = Instant::now();
        let _ = rtk(home.path(), &bin, args).output().expect("run rtk");
        started.elapsed()
    };
    timed(&["--version"]);
    for _ in 0..2 {
        let without_probe = timed(&["llm-proxy", "stats"]);
        let with_probe = timed(&["llm-proxy", "status"]);
        assert!(
            with_probe < without_probe + Duration::from_secs(2),
            "status took {with_probe:?}, stats {without_probe:?}"
        );
    }
}

fn serve_health() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let bind = listener.local_addr().expect("address").to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let body = r#"{"service":"rtk-proxy"}"#;
            let _ = write!(
                reader.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    bind
}

#[test]
fn uninstall_says_when_an_rtk_proxy_still_answers_after_its_copy_is_removed() {
    let home = common::tempdir();
    let bin = home.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    let managed = data_dir(home.path()).join("bin/rtk-proxy");
    script(&managed, "exit 0");
    let bind = serve_health();

    let out = rtk(home.path(), &bin, &["init", "-g", "--uninstall"])
        .env("RTK_PROXY_BIND", &bind)
        .output()
        .expect("run rtk");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(out.status.success(), "{text}");
    assert!(!managed.exists(), "{text}");
    assert!(text.contains(&format!("still answers on {bind}")), "{text}");
}
