//! File operands rtk globs itself when the caller left them unexpanded (PowerShell, cmd), and
//! the fallback to the MSYS child's own globbing once the expanded list would not fit on a
//! Windows command line. Each case spawns rtk with no shell in between, so the operands reach it
//! exactly as typed, with Git for Windows' tools first on PATH; skipped when they are absent.
//!
//! `wc -- -l` runs everywhere: it needs only a `wc`.

use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
use std::process::Output;

mod common;

/// Git for Windows' `usr\bin`, where its MSYS `ls`, `wc`, `grep` and `find` live: `git.exe` sits
/// in `<root>/cmd`, `<root>/mingw64/bin` or `<root>/bin`, so walk up to the ancestor holding them.
#[cfg(windows)]
fn msys_bin() -> Option<PathBuf> {
    let git = which::which("git").ok()?;
    let bin = git
        .ancestors()
        .map(|root| root.join("usr").join("bin"))
        .find(|bin| {
            ["ls", "wc", "grep", "find"]
                .iter()
                .all(|tool| bin.join(format!("{tool}.exe")).is_file())
        })?;
    // Only an MSYS build globs its own operands, which the fallback relies on.
    let wc = std::fs::read(bin.join("wc.exe")).ok()?;
    String::from_utf8_lossy(&wc)
        .to_ascii_lowercase()
        .contains("msys-2.0.dll")
        .then_some(bin)
}

/// `rtk args…` in `dir`, with `bin` (if any) first on PATH.
fn rtk(dir: &Path, bin: Option<&Path>, args: &[&str]) -> Output {
    let mut cmd = common::rtk_command();
    if let Some(bin) = bin {
        let mut path = bin.as_os_str().to_os_string();
        path.push(if cfg!(windows) { ";" } else { ":" });
        path.push(std::env::var_os("PATH").unwrap_or_default());
        cmd.env("PATH", path);
    }
    cmd.args(args)
        .current_dir(dir)
        .output()
        .expect("failed to run rtk")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n")
}

fn describe(out: &Output) -> String {
    format!(
        "exit {:?}\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn write(dir: &Path, name: &str, content: &str) {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create fixture directory");
    }
    std::fs::write(path, content).expect("write fixture");
}

/// `rtk wc -- -l` counts the file named `-l`: the `--` clap consumed is restored before wc's
/// grammar reads the arguments, so `-l` is an operand and not the lines flag reading stdin.
#[test]
fn wc_counts_a_file_named_like_a_flag_after_double_dash() {
    #[cfg(windows)]
    let Some(bin) = msys_bin() else {
        eprintln!("skipping: no Git for Windows MSYS tools found");
        return;
    };
    #[cfg(windows)]
    let bin = Some(bin.as_path());
    #[cfg(not(windows))]
    let bin = None;

    let dir = common::tempdir();
    write(dir.path(), "-l", "ab\n");
    let out = rtk(dir.path(), bin, &["wc", "--", "-l"]);
    assert!(out.status.success(), "{}", describe(&out));
    assert_eq!(stdout(&out).trim(), "1L 1W 3B", "{}", describe(&out));
}

/// A tree whose globs each match something, from PowerShell's point of view: nothing expanded.
#[cfg(windows)]
fn small_tree() -> tempfile::TempDir {
    let dir = common::tempdir();
    write(dir.path(), "a.txt", "a\n");
    write(dir.path(), "c.txt", "c\nc\n");
    write(dir.path(), "b.rs", "x\n");
    write(dir.path(), "sub/x.rs", "x\n");
    write(dir.path(), "sub/d.txt", "d\n");
    dir
}

#[cfg(windows)]
#[test]
fn unexpanded_globs_are_expanded_by_rtk() {
    let Some(bin) = msys_bin() else {
        eprintln!("skipping: no Git for Windows MSYS tools found");
        return;
    };
    let dir = small_tree();
    let run = |args: &[&str]| rtk(dir.path(), Some(&bin), args);

    let out = run(&["wc", "-l", "*.txt"]);
    assert!(out.status.success(), "wc: {}", describe(&out));
    assert_eq!(
        stdout(&out).trim(),
        "1 a.txt\n2 c.txt\nΣ 3",
        "wc: {}",
        describe(&out)
    );

    let out = run(&["grep", "-c", "x", "*.rs"]);
    assert!(out.status.success(), "grep: {}", describe(&out));
    assert_eq!(stdout(&out).trim(), "1", "grep: {}", describe(&out));

    // `./s*` is a starting point, expanded; `-name *.rs` is find's pattern, kept.
    let out = run(&["find", "./s*", "-name", "*.rs"]);
    assert!(out.status.success(), "find: {}", describe(&out));
    let found = stdout(&out);
    assert!(found.contains("x.rs"), "find: {}", describe(&out));
    assert!(!found.contains("b.rs"), "find: {}", describe(&out));

    // Legacy `find <pattern> <path>` with an action: rewritten as `s* -name *.rs -exec …`, and
    // the starting point `s*` expanded in that rebuilt argv.
    let out = run(&["find", "*.rs", "s*", "-exec", "echo", "hit", "{}", ";"]);
    assert!(out.status.success(), "legacy find: {}", describe(&out));
    assert_eq!(
        stdout(&out).trim(),
        "hit sub/x.rs",
        "legacy find: {}",
        describe(&out)
    );

    // `-I *.txt` is ls's ignore pattern, kept; `sub` is the operand.
    let out = run(&["ls", "-I", "*.txt", "sub"]);
    assert!(out.status.success(), "ls: {}", describe(&out));
    let listed = stdout(&out);
    assert!(listed.contains("x.rs"), "ls: {}", describe(&out));
    assert!(!listed.contains("d.txt"), "ls: {}", describe(&out));
}

/// Enough long names that `*.txt` expanded is ~99,000 characters, three times what a Windows
/// command line holds. Every file holds an `x`.
#[cfg(windows)]
const MANY: usize = 3000;

#[cfg(windows)]
fn many_files() -> tempfile::TempDir {
    let dir = common::tempdir();
    for n in 0..MANY {
        write(
            dir.path(),
            &format!("longer_file_name_number_{n:04}.txt"),
            "x\n",
        );
    }
    dir
}

/// Past the limit the MSYS child gets `*.txt` as typed and globs it itself, as it did before
/// rtk expanded operands; without that fallback each of these fails with `os error 206`.
#[cfg(windows)]
#[test]
fn globs_past_the_command_line_limit_are_left_to_the_msys_child() {
    let Some(bin) = msys_bin() else {
        eprintln!("skipping: no Git for Windows MSYS tools found");
        return;
    };
    let dir = many_files();
    let run = |args: &[&str]| rtk(dir.path(), Some(&bin), args);
    let first = "longer_file_name_number_0000.txt";
    let last = format!("longer_file_name_number_{:04}.txt", MANY - 1);

    let out = run(&["wc", "-l", "*.txt"]);
    assert!(out.status.success(), "wc: {}", describe(&out));
    let counted = stdout(&out);
    let lines: Vec<&str> = counted.trim().lines().collect();
    assert_eq!(lines.len(), MANY + 1, "wc: {}", describe(&out));
    assert_eq!(lines[0], format!("1 {first}"));
    assert_eq!(lines[MANY], format!("Σ {MANY}"));

    let out = run(&["grep", "-c", "x", "*.txt"]);
    assert!(out.status.success(), "grep: {}", describe(&out));
    let counts = stdout(&out);
    assert_eq!(
        counts.trim().lines().count(),
        MANY,
        "grep: {}",
        describe(&out)
    );
    assert!(
        counts.contains(&format!("{last}:1")),
        "grep: {}",
        describe(&out)
    );

    // Plain grep captures and groups the matches itself, through another spawn than `-c`'s.
    // The listing is capped; the header counts every file.
    let out = run(&["grep", "x", "*.txt"]);
    assert!(out.status.success(), "grep: {}", describe(&out));
    let matched = stdout(&out);
    assert!(
        matched.contains(&format!("{MANY} matches in {MANY} files")),
        "grep: {}",
        describe(&out)
    );
    assert!(
        matched.contains(&format!("{first}:x")),
        "grep: {}",
        describe(&out)
    );

    let out = run(&["ls", "*.txt"]);
    assert!(out.status.success(), "ls: {}", describe(&out));
    let listed = stdout(&out);
    assert!(listed.contains(first), "ls: {}", describe(&out));

    // find's starting points: an action runs find verbatim, `-newer` compresses its output.
    // Spelled `./*.txt`: a bare `*.txt` first is the legacy `find <pattern>` form (#2995).
    let one = "longer_file_name_number_0001.txt";
    let out = run(&[
        "find",
        "./*.txt",
        "-name",
        "*_0001.txt",
        "-exec",
        "echo",
        "hit",
        "{}",
        ";",
    ]);
    assert!(out.status.success(), "find -exec: {}", describe(&out));
    assert_eq!(
        stdout(&out).trim(),
        format!("hit ./{one}"),
        "find -exec: {}",
        describe(&out)
    );

    write(dir.path(), "b.rs", "x\n");
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(dir.path().join("b.rs"))
        .and_then(|f| f.set_modified(hour_ago))
        .expect("age b.rs");
    let out = run(&[
        "find",
        "./*.txt",
        "-name",
        "*_0001.txt",
        "-type",
        "f",
        "-newer",
        "b.rs",
    ]);
    assert!(out.status.success(), "find -newer: {}", describe(&out));
    assert!(
        stdout(&out).contains(one),
        "find -newer: {}",
        describe(&out)
    );

    // One starting point as typed is still find's to glob, not one path for rtk to walk.
    let out = run(&["find", "./*.txt", "-name", "*_0001.txt"]);
    assert!(out.status.success(), "find: {}", describe(&out));
    assert!(stdout(&out).contains(one), "find: {}", describe(&out));

    // A limit the caller set still leaves the rest recoverable on this route, which failed
    // before rtk expanded operands: the hint's recall returns every file not shown.
    let shown = 5;
    for flag in ["-m", "--max"] {
        let out = run(&["find", "./*.txt", "-name", "*.txt", flag, "5"]);
        assert!(out.status.success(), "find {flag}: {}", describe(&out));
        let listed = stdout(&out);
        assert!(
            listed.contains(&format!("+{} more", MANY - shown)),
            "find {flag}: {}",
            describe(&out)
        );
        let hash = listed
            .split("rtk recall ")
            .nth(1)
            .and_then(|rest| rest.split(']').next())
            .unwrap_or_else(|| panic!("find {flag}: no recovery hint\n{}", describe(&out)));
        let recalled = run(&["recall", hash]);
        assert!(recalled.status.success(), "recall: {}", describe(&recalled));
        let names: std::collections::BTreeSet<String> = stdout(&recalled)
            .lines()
            .filter(|l| l.starts_with("longer_file_name_number_") && l.ends_with(".txt"))
            .map(str::to_string)
            .collect();
        assert_eq!(
            names.len(),
            MANY - shown,
            "find {flag} recall: {}",
            describe(&recalled)
        );
        assert!(
            !listed
                .lines()
                .any(|l| names.iter().any(|n| l.contains(n.as_str()))),
            "find {flag}: a shown file was also recalled\n{}",
            describe(&out)
        );
    }
}

/// rg has no globbing of its own to fall back to, so past the limit rtk says why it cannot
/// spawn it instead of passing on `os error 206`. The check runs before the spawn, so this needs
/// no rg on PATH.
#[cfg(windows)]
#[test]
fn rg_past_the_command_line_limit_names_the_limit() {
    let Some(bin) = msys_bin() else {
        eprintln!("skipping: no Git for Windows MSYS tools found");
        return;
    };
    let dir = many_files();
    // A count, a file list and a plain search: rtk reads each mode's output differently, and
    // none of them may reach the spawn with the line expanded.
    for args in [
        &["rg", "-c", "x", "*.txt"][..],
        &["rg", "-l", "x", "*.txt"],
        &["rg", "x", "*.txt"],
    ] {
        let out = rtk(dir.path(), Some(&bin), args);
        assert!(!out.status.success(), "{args:?}: {}", describe(&out));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("past Windows' limit of 32767"),
            "{args:?}: {}",
            describe(&out)
        );
        assert!(
            !stderr.contains("os error 206"),
            "{args:?}: {}",
            describe(&out)
        );
        // bash would start the native rg with the same limit, so it is not suggested.
        assert!(
            !stderr.contains("from bash"),
            "{args:?}: {}",
            describe(&out)
        );
    }
}

/// `args` run by `cmd` in `dir` with `input` on its stdin, or nothing on it when `input` is None.
#[cfg(windows)]
fn output_with_stdin(mut cmd: std::process::Command, dir: &Path, input: Option<&[u8]>) -> Output {
    use std::io::Write;
    use std::process::Stdio;
    cmd.current_dir(dir)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn");
    if let Some(input) = input {
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input)
            .expect("write stdin");
    }
    child.wait_with_output().expect("wait")
}

/// A glob rtk expanded reaches files whose bytes are not UTF-8 text, and the search prints them
/// exactly as the engine run on the file itself does: a byte `ff` decoded through the console
/// code page came out as `c2 a0`, with exit 0 (#4822). Captured, `-o` and stdin-plus-file runs
/// each reach the engine through a different path. rg's half needs an rg on PATH.
#[cfg(windows)]
#[test]
fn expanded_search_operands_keep_the_files_bytes() {
    let Some(bin) = msys_bin() else {
        eprintln!("skipping: no Git for Windows MSYS tools found");
        return;
    };
    let dir = common::tempdir();
    std::fs::write(dir.path().join("data.bin"), b"prefix x\xffsuffix\n").expect("write data.bin");

    let mut engines = vec![("grep", bin.join("grep.exe"))];
    match which::which("rg") {
        Ok(rg) => engines.push(("rg", rg)),
        Err(_) => eprintln!("rg not on PATH: checking grep only"),
    }
    for (engine, native) in &engines {
        // rg's `.` matches only UTF-8 unless the pattern turns Unicode off.
        let only = if *engine == "rg" { "(?-u)x.*" } else { "x.*" };
        let forms: [(&[&str], Option<&[u8]>); 3] = [
            (&["-a", "x"], None),
            (&["-a", "-o", only], None),
            (&["-a", "x", "-"], Some(b"x in\n")),
        ];
        for (flags, input) in forms {
            let mut rtk_cmd = common::rtk_command();
            let mut path = bin.as_os_str().to_os_string();
            path.push(";");
            path.push(std::env::var_os("PATH").unwrap_or_default());
            rtk_cmd
                .env("PATH", path)
                .arg(engine)
                .args(flags)
                .arg("*.bin");
            let got = output_with_stdin(rtk_cmd, dir.path(), input);

            let mut native_cmd = common::native_command(&native.to_string_lossy());
            native_cmd.args(flags).arg("data.bin");
            let want = output_with_stdin(native_cmd, dir.path(), input);

            assert!(
                want.stdout.contains(&0xff),
                "{engine} {flags:?}: the native run should print the byte"
            );
            // rg searches stdin and the file in parallel, so only their order may differ.
            let lines = |out: &[u8]| {
                let mut lines: Vec<Vec<u8>> =
                    out.split(|b| *b == b'\n').map(<[u8]>::to_vec).collect();
                lines.sort();
                lines
            };
            assert_eq!(
                lines(&got.stdout),
                lines(&want.stdout),
                "{engine} {flags:?} *.bin: {}",
                describe(&got)
            );
            assert_eq!(got.status.code(), want.status.code(), "{engine} {flags:?}");
        }
    }
}
