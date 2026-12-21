#![cfg(windows)]
//! Regressions for #3727 and #5579: every argument has to reach an MSYS/Cygwin
//! child intact. The MSYS runtime unescapes backslashes and expands globs,
//! braces and `~` in any argument that is not double-quoted on the raw command
//! line. Skipped when no Git for Windows grep is around.

use std::path::{Path, PathBuf};

mod common;

/// `git.exe` sits in `<root>/cmd`, `<root>/mingw64/bin` or `<root>/bin`, so walk
/// up until an ancestor also has `usr/bin/grep.exe` under it.
fn msys_grep() -> Option<PathBuf> {
    let git = which::which("git").ok()?;
    for root in git.ancestors() {
        let candidate = root.join("usr").join("bin").join("grep.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// A `--version` probe cannot tell an MSYS grep from a native one, and only the
/// MSYS build parses its command line by the Cygwin rules under test here.
fn imports_msys_runtime(exe: &Path) -> bool {
    let Ok(bytes) = std::fs::read(exe) else {
        return false;
    };
    String::from_utf8_lossy(&bytes)
        .to_ascii_lowercase()
        .contains("msys-2.0.dll")
}

/// Run `rtk grep <args>` with Git for Windows' MSYS grep first on PATH, in a
/// temp dir holding `fixture` as `name`. `None` when no MSYS grep is around.
fn rtk_grep_with_msys(name: &str, fixture: &str, args: &[&str]) -> Option<(i32, String, String)> {
    let Some(grep) = msys_grep() else {
        eprintln!("skipping: no Git for Windows grep found");
        return None;
    };
    if !imports_msys_runtime(&grep) {
        eprintln!("skipping: {} is not MSYS-linked", grep.display());
        return None;
    }

    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join(name), fixture).expect("write fixture");

    // Put that grep first on PATH so `rtk grep` resolves to the binary under
    // test whatever else the machine has installed.
    let grep_dir = grep.parent().expect("grep.exe has a parent directory");
    let mut path = grep_dir.as_os_str().to_os_string();
    path.push(";");
    path.push(std::env::var_os("PATH").unwrap_or_default());

    let out = common::rtk_command()
        .arg("grep")
        .args(args)
        .current_dir(dir.path())
        .env("PATH", &path)
        .output()
        .expect("failed to run rtk");

    Some((
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

fn assert_count(args: &[&str], name: &str, fixture: &str, expected: &str) {
    let Some((code, stdout, stderr)) = rtk_grep_with_msys(name, fixture, args) else {
        return;
    };
    assert_eq!(
        code, 0,
        "rtk grep {args:?} exited {code}, expected 0\nstdout: {stdout:?}\nstderr: {stderr:?}"
    );
    assert_eq!(
        stdout.trim(),
        expected,
        "MSYS grep received a mangled argument for {args:?}\nstdout: {stdout:?}\nstderr: {stderr:?}"
    );
}

const JSONL: &str = r#"{"type":"user","id":1}
{"role":"assistant","id":2}
"#;

const ESCAPES: &str = "axb\na*b\na?b\n(x)\n";

#[test]
fn quoted_pattern_reaches_msys_grep_intact() {
    assert_count(&["-c", r#""type""#, "q.jsonl"], "q.jsonl", JSONL, "1");
}

#[test]
fn escaped_star_reaches_msys_grep_intact() {
    // Unquoted, MSYS turns `a\*b` into `a*b`, which matches all three lines.
    assert_count(&["-c", r"a\*b", "t.txt"], "t.txt", ESCAPES, "1");
}

#[test]
fn escaped_group_reaches_msys_grep_intact() {
    // `\(x\)` is a BRE group matching `x` (lines 1 and 4); unquoted, MSYS
    // passes `(x)`, which matches only the literal on line 4.
    assert_count(&["-c", r"\(x\)", "t.txt"], "t.txt", ESCAPES, "2");
}

#[test]
fn glob_pattern_is_not_expanded_by_msys() {
    // `t*` matches every line as a regex; unquoted, MSYS globs it into the
    // file name `t.txt`, which matches none.
    assert_count(&["-c", "t*", "t.txt"], "t.txt", ESCAPES, "4");
}

#[test]
fn escaped_backslash_reaches_msys_grep_intact() {
    // `C:\\U*sers` matches the literal `C:\Users`. Inside double quotes MSYS
    // turns every `\\` into `\`, not only a run before a quote as MSVCRT does,
    // so the MSVCRT/libuv encoding would hand grep `C:\U*sers` (`\U` is just
    // `U`), which matches nothing. Backslashes have to be doubled for MSYS.
    assert_count(
        &["-c", r"C:\\U*sers", "p.txt"],
        "p.txt",
        "C:\\Users\\x\n",
        "1",
    );
}
