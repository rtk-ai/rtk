mod common;

use std::fs;
use std::path::Path;
use std::process::Output;

fn run(dir: &Path, args: &[&str], native: bool) -> Output {
    let mut cmd = common::rtk_command();
    cmd.current_dir(dir).args(args);
    if native {
        cmd.env("PATH", dir.join("no-tools"));
    }
    cmd.output().unwrap()
}

fn stdout(out: Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().replace("\r\n", "\n")
}

fn rejected(dir: &Path, args: &[&str], code: i32) {
    let out = run(dir, args, true);
    assert_eq!(out.status.code(), Some(code), "{args:?} {out:?}");
    assert!(out.stdout.is_empty(), "{args:?} {out:?}");
    assert!(!out.stderr.is_empty(), "{args:?}");
}

#[test]
fn rejects_unsupported_options_before_printing() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::write(dir.join("ok"), "TODO\n").unwrap();
    for args in [
        &["ls", "-d", "ok"][..],
        &["ls", "-t"],
        &["ls", "-S"],
        &["ls", "-r"],
        &["ls", "--ignore=ok"],
        &["ls", "-I", "ok"],
        &["ls", "-R", "."],
        &["wc", "-L", "ok"],
        &["wc", "--max-line-length", "ok"],
        &["wc", "--total=never", "ok"],
        &["tree", "ok", "."],
        &["tree", "-I", "ok"],
        &["tree", "-P", "*.txt"],
        &["tree", "--level=1"],
        &["tree", "-L", "0"],
        &["tree", "-L"],
        &["tree", "missing"],
        &["ls", "missing"],
        &["grep", "-w", "TOD", "ok"],
        &["grep", "-F", ".", "ok"],
        &["rg", "-S", "Tod", "ok"],
        &["rg", "-A1", "T", "ok"],
        &["grep", "-B1", "T", "ok"],
        &["rg", "-C1", "T", "ok"],
        &["grep", r"a\|b", "ok"],
        &["grep", "TODO", "ok", "missing"],
        &["rg", "TODO", "missing"],
        &["rg", "--files"],
        &["grep", "-l", "TODO", "ok"],
        &["rg", "-m"],
    ] {
        rejected(dir, args, 2);
    }
    rejected(dir, &["wc", "missing"], 1);
    fs::write(dir.join("encoded"), [0xff, 0xfe, 65, 0]).unwrap();
    for cmd in ["grep", "rg"] {
        rejected(dir, &[cmd, "A", "encoded"], 2);
    }
}

#[test]
fn native_ls_preserves_blocks_order_and_partial_errors() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::create_dir(dir.join("one")).unwrap();
    fs::create_dir(dir.join("two")).unwrap();
    fs::write(dir.join("one/z"), "").unwrap();
    fs::write(dir.join("one/a"), "12345").unwrap();
    fs::write(dir.join("-dash"), "x").unwrap();
    assert_eq!(stdout(run(dir, &["ls", "one"], true)), "a\nz\n");
    let out = run(dir, &["ls", "two", "one", "missing", "--", "-dash"], true);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("missing"));
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().replace("\r\n", "\n"),
        "-dash\n\none:\na\nz\n\ntwo:\n(empty)\n"
    );
}

#[test]
fn native_tree_counts_depth_and_shows_noise_only_on_request() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::create_dir_all(dir.join("target/sub")).unwrap();
    fs::create_dir(dir.join("src")).unwrap();
    fs::write(dir.join("src/code"), "").unwrap();
    assert_eq!(
        stdout(run(dir, &["tree", "-L1"], true)).trim(),
        ".\n└── src"
    );
    let all = stdout(run(dir, &["tree", "--all", "-d"], true));
    assert!(all.contains("sub"));
    assert!(!all.contains("code"));
}

#[test]
fn recursive_search_skips_binary_and_non_utf8_files() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::create_dir_all(dir.join(".git/objects")).unwrap();
    fs::write(dir.join(".git/objects/blob"), b"x\xff").unwrap();
    fs::write(dir.join("encoded"), b"caf\xe9 needle").unwrap();
    fs::write(dir.join("binary"), b"x\0binary-only").unwrap();
    fs::create_dir(dir.join("text")).unwrap();
    fs::write(dir.join("text/source"), "first\nx in text\n").unwrap();

    // Only grep walks the hidden .git directory.
    for (cmd, flags, warning) in [
        ("grep", "-rn", "grep: 2 files skipped (not UTF-8)"),
        ("rg", "-n", "rg: 1 file skipped (not UTF-8)"),
    ] {
        let valid = run(dir, &[cmd, flags, "x", "text"], true);
        assert!(
            valid.status.success() && valid.stderr.is_empty(),
            "{valid:?}"
        );

        let out = run(dir, &[cmd, flags, "x", "."], true);
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim_end(), warning);
        let matches = stdout(out);
        assert_eq!(matches.lines().count(), 1, "{cmd}: {matches}");
        assert!(
            matches.ends_with("source:2:x in text\n"),
            "{cmd}: {matches}"
        );

        for pattern in ["needle", "binary-only"] {
            let out = run(dir, &[cmd, flags, pattern, "."], true);
            assert_eq!(out.status.code(), Some(1), "{cmd}: {out:?}");
            assert!(out.stdout.is_empty(), "{out:?}");
            assert_eq!(String::from_utf8_lossy(&out.stderr).trim_end(), warning);
        }

        rejected(dir, &[cmd, flags, "x", "binary"], 2);
    }
}

#[test]
fn grep_and_rg_apply_their_own_ignore_rules() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::create_dir_all(dir.join(".git/info")).unwrap();
    fs::write(dir.join(".git/info/exclude"), "local-only\n").unwrap();
    fs::write(dir.join(".gitignore"), "ignored\n").unwrap();
    for name in ["ignored", "local-only", "global-only", ".hidden", "visible"] {
        fs::write(dir.join(name), "needle\n").unwrap();
    }
    let grep = stdout(run(dir, &["grep", "-rn", "needle", "."], true));
    let config = tempfile::tempdir().unwrap();
    fs::create_dir(config.path().join("git")).unwrap();
    fs::write(config.path().join("git/ignore"), "global-only\n").unwrap();
    let rg = stdout(
        common::rtk_command()
            .current_dir(dir)
            .env("XDG_CONFIG_HOME", config.path())
            .env("PATH", dir.join("no-tools"))
            .args(["rg", "-n", "needle", "."])
            .output()
            .unwrap(),
    );
    for name in ["ignored", "local-only", "global-only", ".hidden"] {
        assert!(grep.contains(name));
        assert!(!rg.contains(name));
    }
    assert!(rg.contains("visible"));
}

#[test]
fn supported_forms_match_installed_tools() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::create_dir(dir.join("src")).unwrap();
    fs::write(dir.join("src/a"), "alpha beta\nbeta\n").unwrap();
    fs::write(dir.join("-dash"), "alpha\n").unwrap();
    for args in [
        &["ls", "src"][..],
        &["ls", "--", "-dash"],
        &["wc", "-l", "--", "-dash"],
        &["wc", "src/a"],
        // BSD wc stops parsing options at the first file operand.
        &["wc", "-lw", "--", "src/a", "-dash"],
        &["tree", "-L", "1", "src"],
        &["grep", "-in", "ALPHA", "src/a"],
        &["rg", "-vn", "beta", "src/a"],
        &["rg", "--max-count=1", "beta", "src/a"],
    ] {
        let Ok(tool) = which::which(args[0]) else {
            continue;
        };
        if tool.file_name().unwrap().eq_ignore_ascii_case("tree.com") {
            continue;
        }
        let real = run(dir, args, false);
        let native = run(dir, args, true);
        assert_eq!(native.status.code(), real.status.code(), "{args:?}");
        assert_eq!(native.stdout, real.stdout, "{args:?}");
    }
}

#[test]
fn native_wc_and_search_work_without_tools() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::write(dir.join("-dash"), "a b\na c\n").unwrap();
    assert_eq!(
        stdout(run(dir, &["wc", "--bytes", "--", "-dash"], true)).trim(),
        "8"
    );
    assert_eq!(
        stdout(run(dir, &["wc", "-l", "--", "-dash"], true)).trim(),
        "2"
    );
    let counts = stdout(run(dir, &["wc", "-l", "--", "-dash", "-dash"], true));
    assert_eq!(counts.lines().last(), Some("Σ 4"));
    for cmd in ["rg", "grep"] {
        let args = [cmd, "-in", "--max-count=1", "-e", "A", "--", "-dash"];
        assert_eq!(stdout(run(dir, &args, true)).trim(), "1:a b");
        let out = run(dir, &[cmd, "-v", "a", "--", "-dash"], true);
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn existing_executable_keeps_control_of_its_exit_status() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("input"), "text").unwrap();
    for cmd in ["ls", "wc", "tree", "grep", "rg"] {
        #[cfg(windows)]
        fs::write(dir.path().join(format!("{cmd}.cmd")), "@exit /b 37\r\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = dir.path().join(cmd);
            fs::write(&file, "#!/bin/sh\nexit 37\n").unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut child = common::rtk_command();
        child
            .current_dir(dir.path())
            .env("PATH", dir.path())
            .arg(cmd);
        if matches!(cmd, "grep" | "rg") {
            child.arg("text");
        }
        let out = child.arg("input").output().unwrap();
        assert_eq!(out.status.code(), Some(37), "{cmd}: {out:?}");
    }
}

#[test]
fn piped_wc_counts_stdin() {
    use std::io::Write;
    use std::process::Stdio;
    let dir = tempfile::tempdir().unwrap();
    let mut child = common::rtk_command()
        .current_dir(dir.path())
        .env("PATH", dir.path())
        .args(["wc", "-l"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"first\nsecond\nlast")
        .unwrap();
    assert_eq!(stdout(child.wait_with_output().unwrap()).trim(), "2");
}

#[test]
fn native_ls_caps_each_directory_and_counts_all_omissions() {
    let dir = tempfile::tempdir().unwrap();
    for root in ["one", "two"] {
        let root = dir.path().join(root);
        fs::create_dir_all(root.join("node_modules")).unwrap();
        for index in 0..52 {
            // Size ordering would push the first name behind the display cap.
            fs::write(root.join(format!("file{index:02}")), vec![b'x'; 52 - index]).unwrap();
        }
    }
    let out = stdout(run(dir.path(), &["ls", "one", "two"], true));
    assert_eq!(out.lines().filter(|l| *l == "file00").count(), 2);
    assert!(!out.lines().any(|l| l == "file51"));
    assert!(out.contains("4 more, 2 filtered"), "{out}");
    let out = stdout(run(dir.path(), &["ls"], true));
    assert!(out.contains("one") && out.contains("two"));
}
