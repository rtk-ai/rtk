//! File operands rtk globs itself when the caller left them unexpanded (PowerShell, cmd), and
//! the fallback to the MSYS child's own globbing once the expanded list would not fit on a
//! Windows command line. Each case spawns rtk with no shell in between, so the operands reach it
//! exactly as typed, with Git for Windows' tools first on PATH; skipped when they are absent.
//!
//! What does not depend on the glob runs everywhere: `wc -- -l`, the bytes and the caps of a
//! search, and when `find` says how to see the rest.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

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
    rtk_command(bin)
        .args(args)
        .current_dir(dir)
        .output()
        .expect("failed to run rtk")
}

/// rtk, with `bin` (if any) first on PATH.
fn rtk_command(bin: Option<&Path>) -> Command {
    let mut cmd = common::rtk_command();
    if let Some(bin) = bin {
        let mut path = bin.as_os_str().to_os_string();
        path.push(if cfg!(windows) { ";" } else { ":" });
        path.push(std::env::var_os("PATH").unwrap_or_default());
        cmd.env("PATH", path);
    }
    cmd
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
/// In the C locale, where grep's `.` matches any byte.
fn output_with_stdin(mut cmd: Command, dir: &Path, input: Option<&[u8]>) -> Output {
    use std::io::Write;
    cmd.current_dir(dir)
        .env("LC_ALL", "C")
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

/// The search engines to check, each with the binary rtk runs for it, and the directory to put
/// first on PATH. None without a grep; rg only where it is installed.
struct Engines {
    bin: Option<PathBuf>,
    found: Vec<(&'static str, PathBuf)>,
}

impl Engines {
    fn find() -> Option<Self> {
        #[cfg(windows)]
        let bin = Some(msys_bin()?);
        #[cfg(not(windows))]
        let bin: Option<PathBuf> = None;
        let grep = match &bin {
            Some(bin) => bin.join("grep.exe"),
            None => which::which("grep").ok()?,
        };
        let mut found = vec![("grep", grep)];
        match which::which("rg") {
            Ok(rg) => found.push(("rg", rg)),
            Err(_) => eprintln!("rg not on PATH: checking grep only"),
        }
        Some(Self { bin, found })
    }

    fn rtk(&self, dir: &Path, args: &[&str], input: Option<&[u8]>) -> Output {
        let mut cmd = rtk_command(self.bin.as_deref());
        cmd.args(args);
        output_with_stdin(cmd, dir, input)
    }
}

/// How a test names the file `<stem>.bin`: as it is and, where rtk expands globs, as one.
fn spellings(stem: &str) -> Vec<String> {
    let mut names = vec![format!("{stem}.bin")];
    if cfg!(windows) {
        names.push(format!("{stem}*.bin"));
    }
    names
}

fn count(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .filter(|window| *window == needle)
        .count()
}

/// A search prints the bytes of the file, as the engine itself does, whether or not they are
/// UTF-8: a byte `ff` decoded through the console code page came out as `c2 a0`, with exit 0
/// (#4822). Captured, `-o` and stdin-plus-file runs each reach the engine through a different
/// path.
#[test]
fn a_search_prints_the_bytes_of_the_file() {
    let Some(engines) = Engines::find() else {
        eprintln!("skipping: no grep found");
        return;
    };
    let dir = common::tempdir();
    std::fs::write(
        dir.path().join("data.bin"),
        b"prefix x\xffsuffix\nlatin x\xe9\r\n",
    )
    .expect("write data.bin");

    for (engine, native) in &engines.found {
        // rg's `.` matches only UTF-8 unless the pattern turns Unicode off.
        let only = if *engine == "rg" { "(?-u)x.*" } else { "x.*" };
        let forms: [(&[&str], Option<&[u8]>); 3] = [
            (&["-a", "x"], None),
            (&["-a", "-o", only], None),
            (&["-a", "x", "-"], Some(b"x in\n")),
        ];
        for (flags, input) in forms {
            let mut native_cmd = common::native_command(&native.to_string_lossy());
            native_cmd.args(flags).arg("data.bin");
            let want = output_with_stdin(native_cmd, dir.path(), input);
            assert!(
                want.stdout.contains(&0xff) && want.stdout.contains(&0xe9),
                "{engine} {flags:?}: the native run should print the bytes"
            );

            for operand in spellings("data") {
                let args = [&[*engine], flags, &[operand.as_str()]].concat();
                let got = engines.rtk(dir.path(), &args, input);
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
                    "{args:?}: {}",
                    describe(&got)
                );
                assert_eq!(got.status.code(), want.status.code(), "{args:?}");
            }
        }
    }
}

/// stdin next to a file streams, and the cap counts what both print, UTF-8 or not.
#[test]
fn a_streamed_search_stops_at_its_cap() {
    let Some(engines) = Engines::find() else {
        eprintln!("skipping: no grep found");
        return;
    };
    let dir = common::tempdir();
    let text = b"hit x\n".repeat(1000);
    let bytes = b"hit x\xff\n".repeat(1000);
    std::fs::write(dir.path().join("text.bin"), &text).expect("write text.bin");
    std::fs::write(dir.path().join("bytes.bin"), &bytes).expect("write bytes.bin");

    for (engine, _) in &engines.found {
        // Only `rtk grep` takes a `--max`; rg stops at the default.
        let (max, cap): (&[&str], usize) = match *engine {
            "grep" => (&["--max", "5"], 5),
            _ => (&[], 200),
        };
        for (stem, input) in [("text", &text), ("bytes", &bytes)] {
            for operand in spellings(stem) {
                let args = [&[*engine], max, &["-a", "x", "-", operand.as_str()]].concat();
                let out = engines.rtk(dir.path(), &args, Some(input));
                assert_eq!(
                    count(&out.stdout, b"hit x"),
                    cap,
                    "{args:?}: {}",
                    describe(&out)
                );
                let notice = format!("[rtk] output capped at {cap} results\n");
                assert_eq!(
                    count(&out.stdout, notice.as_bytes()),
                    1,
                    "{args:?}: {}",
                    describe(&out)
                );
                let kept = if stem == "bytes" { cap } else { 0 };
                assert_eq!(count(&out.stdout, b"x\xff\n"), kept, "{args:?}");
            }
        }
    }
}

/// One line that is not UTF-8 leaves the search grouped and capped. It is printed as it is, and
/// what the cap left out is recalled as text, U+FFFD in place of the byte.
#[test]
fn a_line_that_is_not_utf8_leaves_the_search_capped() {
    let Some(engines) = Engines::find() else {
        eprintln!("skipping: no grep found");
        return;
    };
    let dir = common::tempdir();
    let mut content = b"hit x\xff\n".repeat(6);
    content.extend(b"hit x and then some more text\n".repeat(1000));
    std::fs::write(dir.path().join("a.bin"), &content).expect("write a.bin");
    std::fs::write(dir.path().join("b.bin"), &content).expect("write b.bin");

    let recalled = |out: &Output, nth: usize| {
        let listed = stdout(out);
        let hash = listed
            .split("rtk recall ")
            .nth(nth)
            .and_then(|rest| rest.split(']').next())
            .unwrap_or_else(|| panic!("no recovery hint {nth}\n{}", describe(out)));
        let recalled = engines.rtk(dir.path(), &["recall", hash], None);
        assert!(recalled.status.success(), "recall: {}", describe(&recalled));
        String::from_utf8(recalled.stdout).expect("recalled text is UTF-8")
    };
    let out = engines.rtk(
        dir.path(),
        &["grep", "--max", "5", "-a", "x", "a.bin", "b.bin"],
        None,
    );
    assert!(out.status.success(), "{}", describe(&out));
    assert_eq!(count(&out.stdout, b"hit x\xff\n"), 5, "{}", describe(&out));
    assert_eq!(count(&out.stdout, b"hit x"), 5, "{}", describe(&out));
    // The rest of a.bin, then all of b.bin.
    for (nth, left) in [(1, 1), (2, 6)] {
        let text = recalled(&out, nth);
        assert_eq!(text.matches("hit x\u{FFFD}\n").count(), left, "{text}");
        assert_eq!(text.matches("hit x and").count(), 1000);
    }

    // Without a `--max`, 25 lines of each file.
    for (engine, _) in &engines.found {
        for operand in spellings("a") {
            let out = engines.rtk(dir.path(), &[engine, "-a", "x", &operand], None);
            let shown = (
                count(&out.stdout, b"hit x\xff\n"),
                count(&out.stdout, b"hit x"),
            );
            assert_eq!(shown, (6, 25), "{engine} {operand}: {}", describe(&out));
        }
    }
}

/// The grouped form is printed only when it is shorter than the engine's own output, counted in
/// the bytes each prints as.
#[test]
fn a_search_is_never_longer_than_its_bytes() {
    let Some(engines) = Engines::find() else {
        eprintln!("skipping: no grep found");
        return;
    };
    let dir = common::tempdir();
    let content = [b"x".as_slice(), &[0xff; 40], b"\n"].concat().repeat(26);
    std::fs::write(dir.path().join("data.bin"), &content).expect("write data.bin");
    for (engine, _) in &engines.found {
        // One line past the 25 shown of a file: the note about it is longer than the line.
        let out = engines.rtk(dir.path(), &[engine, "-a", "x", "data.bin"], None);
        assert_eq!(out.stdout, content, "{engine}: {}", describe(&out));
    }
}

/// A message is not file content: what grep says about an operand is passed on as it is, even
/// where the name holds a character rtk uses to stand for a byte.
#[cfg(unix)]
#[test]
fn a_streamed_search_passes_messages_on() {
    let dir = common::tempdir();
    let engines = Engines::find().expect("grep");
    let name = "missing\u{10FF41}";
    let out = engines.rtk(dir.path(), &["grep", "x", "-", name], Some(b"x\n"));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(name),
        "{}",
        describe(&out)
    );
}

/// A Windows console refuses anything but UTF-8, which failed the whole search: there the byte
/// comes out as U+FFFD. The test runs itself again on a console of its own, one without a window,
/// so that it has one wherever it is started from.
#[cfg(windows)]
#[test]
fn a_search_on_a_console_does_not_fail() {
    use std::io::IsTerminal;
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const ON_CONSOLE: &str = "RTK_TEST_ON_CONSOLE";
    let Some(bin) = msys_bin() else {
        eprintln!("skipping: no Git for Windows MSYS tools found");
        return;
    };
    if std::env::var_os(ON_CONSOLE).is_none() {
        let out = Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", "a_search_on_a_console_does_not_fail"])
            .env(ON_CONSOLE, "1")
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .expect("run the test on a console");
        assert!(out.status.success(), "{}", describe(&out));
        assert!(stdout(&out).contains("1 passed"), "{}", describe(&out));
        return;
    }

    // Write access alone would open it too, but then it does not count as a console.
    let console = std::fs::File::options()
        .read(true)
        .write(true)
        .open("CONOUT$")
        .expect("open the console");
    assert!(console.is_terminal());
    let dir = common::tempdir();
    std::fs::write(dir.path().join("data.bin"), b"prefix x\xffsuffix\n").expect("write data.bin");
    for args in [
        &["-a", "x", "*.bin"][..],
        &["-a", "x", "data.bin"],
        &["-a", "-o", "x.*", "data.bin"],
    ] {
        let out = rtk_command(Some(&bin))
            .arg("grep")
            .args(args)
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .stdout(console.try_clone().expect("console handle"))
            .output()
            .expect("run rtk");
        assert!(out.status.success(), "grep {args:?}: {}", describe(&out));
        assert!(out.stderr.is_empty(), "grep {args:?}: {}", describe(&out));
    }
}

/// What `find` leaves out is recoverable, except under a limit the caller set. `-newer` has find
/// itself list the files.
#[test]
fn find_says_how_to_see_the_rest_unless_the_caller_set_the_limit() {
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
    write(dir.path(), "old", "");
    let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(dir.path().join("old"))
        .and_then(|f| f.set_modified(hour_ago))
        .expect("age old");
    for n in 0..200 {
        write(dir.path(), &format!("sub/{n:03}.txt"), "");
    }
    let find = ["find", ".", "-name", "*.txt", "-newer", "old"];
    let out = rtk(dir.path(), bin, &find);
    assert!(stdout(&out).contains("rtk recall "), "{}", describe(&out));
    let out = rtk(dir.path(), bin, &[&find[..], &["-m", "5"]].concat());
    assert!(stdout(&out).contains("+195 more"), "{}", describe(&out));
    assert!(!stdout(&out).contains("rtk recall "), "{}", describe(&out));
}
