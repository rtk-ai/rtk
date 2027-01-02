#![cfg(windows)]
//! Regressions for #3727 and #5579: an argument has to reach an MSYS/Cygwin
//! child intact. Skipped when no Git for Windows grep is around.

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

/// Assert what `rtk grep -c <pattern>` counts in `fixture` through Git for
/// Windows' MSYS grep, with `msys` as the `MSYS` variable when given.
fn assert_count(pattern: &str, fixture: &str, msys: Option<&str>, expected: &str) {
    let Some(grep) = msys_grep() else {
        eprintln!("skipping: no Git for Windows grep found");
        return;
    };
    if !imports_msys_runtime(&grep) {
        eprintln!("skipping: {} is not MSYS-linked", grep.display());
        return;
    }

    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("t.txt"), fixture).expect("write fixture");

    // Put that grep first on PATH so `rtk grep` resolves to the binary under
    // test whatever else the machine has installed.
    let grep_dir = grep.parent().expect("grep.exe has a parent directory");
    let mut path = grep_dir.as_os_str().to_os_string();
    path.push(";");
    path.push(std::env::var_os("PATH").unwrap_or_default());

    let mut rtk = common::rtk_command();
    rtk.args(["grep", "-c", pattern, "t.txt"])
        .current_dir(dir.path())
        .env("PATH", &path);
    if let Some(msys) = msys {
        rtk.env("MSYS", msys);
    }
    let out = rtk.output().expect("failed to run rtk");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "rtk grep -c {pattern} exited {:?}, expected 0\nstdout: {stdout:?}\nstderr: {stderr:?}",
        out.status.code()
    );
    assert_eq!(
        stdout.trim(),
        expected,
        "MSYS grep received a mangled {pattern}\nstdout: {stdout:?}\nstderr: {stderr:?}"
    );
}

const ESCAPES: &str = "axb\na*b\na?b\n(x)\n";

#[test]
fn quoted_pattern_reaches_msys_grep_intact() {
    let jsonl = "{\"type\":\"user\",\"id\":1}\n{\"role\":\"assistant\",\"id\":2}\n";
    assert_count(r#""type""#, jsonl, None, "1");
}

#[test]
fn metacharacters_reach_msys_grep_intact() {
    // Unquoted, MSYS would turn `a\*b` into `a*b` (3 lines), `\(x\)` into `(x)`
    // (1 line) and glob `t*` into the file name.
    assert_count(r"a\*b", ESCAPES, None, "1");
    assert_count(r"\(x\)", ESCAPES, None, "2");
    assert_count("t*", ESCAPES, None, "4");
}

#[test]
fn a_backslash_pair_reaches_msys_grep_intact() {
    // Inside quotes MSYS turns every `\\` into `\`: sent the libuv way, grep
    // would get `C:\U*sers` and count nothing.
    assert_count(r"C:\\U*sers", "C:\\Users\\x\n", None, "1");
}

#[test]
fn noglob_msys_grep_gets_arguments_as_written() {
    // Under `noglob` the runtime unescapes nothing.
    assert_count(r"C:\\U*sers", "C:\\Users\\x\n", Some("noglob"), "1");
    assert_count(r"a\.b", "a.b\naxb\n", Some("noglob"), "1");
}
