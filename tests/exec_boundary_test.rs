//! End-to-end tests for the exec-boundary path: the real rtk binary against stub `docker`,
//! `podman`, `kubectl`, `oc`, `ssh`, `nix` and `ansible` on PATH. Each stub records the argv it
//! received and prints a real captured listing, so every assertion is on what the outer tool
//! was given and what rtk printed from its stdout.
//!
//! What is pinned: the outer argv reaches the tool exactly as typed (nothing injected on the far
//! side), the inner command's filter runs on stdout, stderr and the exit code pass through, stdin
//! reaches the tool, and every fail-closed form prints the tool's stdout byte for byte.

#![cfg(unix)]

mod common;

use std::path::Path;
use std::process::{Output, Stdio};

const FIND: &str = include_str!("fixtures/exec_boundary/find_src_cmds.txt");
const GREP: &str = include_str!("fixtures/exec_boundary/grep_rn_lazylock.txt");

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

/// How the stub produces its stdout.
enum Stdout<'a> {
    Fixture(&'a str),
    Stdin,
}

struct Stub<'a> {
    tool: &'a str,
    stdout: Stdout<'a>,
    stderr: &'a str,
    exit: i32,
}

impl<'a> Stub<'a> {
    fn printing(tool: &'a str, fixture: &'a str) -> Self {
        Self {
            tool,
            stdout: Stdout::Fixture(fixture),
            stderr: "",
            exit: 0,
        }
    }
}

struct Run {
    argv: Vec<String>,
    out: Output,
}

impl Run {
    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.out.stdout).into_owned()
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.out.stderr).into_owned()
    }
}

/// Runs `rtk <args>` with `stub` on PATH and returns the argv the stub received with rtk's
/// output. `stdin` is written to rtk's stdin.
fn run(stub: Stub<'_>, args: &[&str], stdin: Option<&str>) -> Run {
    let dir = tempfile::tempdir().expect("tempdir");
    let argv_file = dir.path().join("argv.txt");
    let fixture_file = dir.path().join("stdout.txt");
    let stub_path = dir.path().join(stub.tool);

    let body = match stub.stdout {
        Stdout::Fixture(text) => {
            std::fs::write(&fixture_file, text).expect("write fixture");
            format!("cat {}", shell_quote(&fixture_file))
        }
        Stdout::Stdin => "cat".to_string(),
    };
    std::fs::write(
        &stub_path,
        format!(
            "#!/bin/sh\nprintf '%s\\0' \"$@\" > {argv}\n{body}\nprintf '%s' {err} >&2\nexit {exit}\n",
            argv = shell_quote(&argv_file),
            err = shell_quote(Path::new(stub.stderr)),
            exit = stub.exit,
        ),
    )
    .expect("write stub");
    let mut perms = std::fs::metadata(&stub_path).expect("stat").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&stub_path, perms).expect("chmod stub");

    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = common::rtk_command();
    cmd.env("PATH", path)
        .env("LC_ALL", "C")
        .current_dir(dir.path())
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn rtk");
    if let Some(input) = stdin {
        use std::io::Write;
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input.as_bytes())
            .expect("write stdin");
    }
    let out = child.wait_with_output().expect("wait rtk");

    let argv = std::fs::read_to_string(&argv_file)
        .unwrap_or_else(|e| {
            panic!(
                "stub never ran ({e}): rtk {args:?}\nstdout={}\nstderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        })
        .split_terminator('\0')
        .map(str::to_string)
        .collect();
    Run { argv, out }
}

/// The argv a tool receives for `rtk <tool> <rest…>`: `<rest…>`.
fn rest(args: &[&str]) -> Vec<String> {
    args[1..].iter().map(|a| (*a).to_string()).collect()
}

/// rtk's find grouping, as `rtk pipe -f find` prints it.
fn is_grouped_find(stdout: &str) -> bool {
    let lines = FIND.lines().count();
    stdout.starts_with(&format!("{lines} files in "))
}

// ── every boundary: unchanged argv, filtered stdout ─────────────────────

#[test]
fn each_boundary_runs_unchanged_and_filters_the_inner_find() {
    let cases: &[&[&str]] = &[
        &["docker", "exec", "box", "find", "src/cmds"],
        &[
            "docker",
            "-H",
            "unix:///run/d.sock",
            "exec",
            "-u",
            "root",
            "-w",
            "/w",
            "box",
            "find",
            "src/cmds",
        ],
        &[
            "docker", "compose", "-f", "c.yml", "exec", "-T", "web", "find", "src/cmds",
        ],
        &["podman", "exec", "-i", "web", "find", "src/cmds"],
        &["podman", "exec", "--latest", "find", "src/cmds"],
        &[
            "kubectl", "-n", "prod", "exec", "pod", "-c", "app", "--", "find", "src/cmds",
        ],
        &[
            "kubectl",
            "exec",
            "deploy/api",
            "--context=stg",
            "--",
            "fd",
            ".",
        ],
        &["oc", "exec", "pod", "--", "find", "src/cmds"],
        &[
            "ssh",
            "-p",
            "2222",
            "-o",
            "BatchMode=yes",
            "box",
            "find",
            "src/cmds",
        ],
        &["ssh", "box", "find src/cmds -type f"],
        &["ssh", "-i", "/k", "--", "box", "find", "src/cmds"],
        &[
            "nix",
            "shell",
            "nixpkgs#findutils",
            "-c",
            "find",
            "src/cmds",
        ],
        &[
            "nix",
            "--offline",
            "develop",
            ".#ci",
            "--impure",
            "--command",
            "find",
            "src/cmds",
        ],
    ];
    for args in cases {
        let r = run(Stub::printing(args[0], FIND), args, None);
        assert_eq!(r.argv, rest(args), "argv changed for {args:?}");
        assert!(r.out.status.success(), "{args:?}: {}", r.stderr());
        let stdout = r.stdout();
        assert!(is_grouped_find(&stdout), "{args:?} not filtered:\n{stdout}");
        assert!(stdout.len() < FIND.len(), "{args:?} grew:\n{stdout}");
    }
}

#[test]
fn a_capped_listing_carries_a_recall_hint() {
    let r = run(
        Stub::printing("kubectl", FIND),
        &["kubectl", "exec", "pod", "--", "find", "src/cmds"],
        None,
    );
    let stdout = r.stdout();
    assert!(stdout.contains("rtk recall "), "{stdout}");
}

#[test]
fn grep_behind_a_boundary_is_grouped_by_file() {
    let args = [
        "kubectl",
        "exec",
        "pod",
        "--",
        "grep",
        "-rn",
        "LazyLock<Regex>",
        "src/core",
    ];
    let r = run(Stub::printing("kubectl", GREP), &args, None);
    assert_eq!(r.argv, rest(&args));
    let stdout = r.stdout();
    let matches = GREP.lines().count();
    assert!(
        stdout.starts_with(&format!("{matches} matches in ")),
        "{stdout}"
    );
}

#[test]
fn rg_through_ssh_is_grouped_by_file() {
    let args = ["ssh", "box", "rg -n LazyLock src/core"];
    let r = run(Stub::printing("ssh", GREP), &args, None);
    assert_eq!(r.argv, rest(&args));
    assert!(r.stdout().contains(" matches in "), "{}", r.stdout());
}

// ── what passes through the boundary ────────────────────────────────────

#[test]
fn stderr_and_exit_code_pass_through() {
    let stub = Stub {
        tool: "docker",
        stdout: Stdout::Fixture(FIND),
        stderr: "find: '/proc/1/fd': Permission denied\n",
        exit: 1,
    };
    let r = run(stub, &["docker", "exec", "box", "find", "src/cmds"], None);
    assert_eq!(r.out.status.code(), Some(1));
    assert!(r.stderr().contains("Permission denied"), "{}", r.stderr());
    assert!(is_grouped_find(&r.stdout()), "{}", r.stdout());
}

#[test]
fn stdin_reaches_the_outer_command() {
    let stub = Stub {
        tool: "docker",
        stdout: Stdout::Stdin,
        stderr: "",
        exit: 0,
    };
    let r = run(
        stub,
        &["docker", "exec", "-i", "box", "find", "src/cmds"],
        Some(FIND),
    );
    assert!(is_grouped_find(&r.stdout()), "{}", r.stdout());
}

#[test]
fn ansible_filters_each_host_block() {
    let body: String = FIND.lines().map(|l| format!("{l}\n")).collect();
    let raw = format!(
        "web1 | CHANGED | rc=0 >>\n{body}web2 | CHANGED | rc=0 >>\n{body}Shared connection to 10.0.0.2 closed.\n"
    );
    let args = [
        "ansible",
        "web",
        "-i",
        "hosts.ini",
        "-m",
        "raw",
        "-a",
        "find src/cmds",
    ];
    let r = run(Stub::printing("ansible", &raw), &args, None);
    assert_eq!(r.argv, rest(&args));
    let stdout = r.stdout();
    assert!(stdout.contains("web1 | CHANGED | rc=0 >>"), "{stdout}");
    assert!(stdout.contains("web2 | CHANGED | rc=0 >>"), "{stdout}");
    let lines = FIND.lines().count();
    assert_eq!(
        stdout.matches(&format!("{lines} files in ")).count(),
        2,
        "{stdout}"
    );
    assert!(!stdout.contains("Shared connection"), "{stdout}");
}

// ── fail closed: every refusal, every spelling ──────────────────────────
//
// One row per rule the module refuses on, with the reason it is refused. Each row must leave
// the outer argv as typed and print what today's path prints: the tool's stdout byte for byte
// (docker, podman, kubectl, oc, nix, ansible), or the ssh TOML filter's output for ssh.

/// Asserts `args` reach the tool unchanged and print the tool's stdout (a find listing)
/// unchanged.
fn assert_passthrough(reason: &str, args: &[&str]) {
    assert_passthrough_of(FIND, reason, args);
}

/// Same, with `stdout` as what the tool prints. A row must print output its inner filter
/// would shrink: otherwise the never-worse guard prints it raw and the row proves nothing.
fn assert_passthrough_of(stdout: &str, reason: &str, args: &[&str]) {
    let r = run(Stub::printing(args[0], stdout), args, None);
    assert_eq!(r.argv, rest(args), "[{reason}] argv changed for {args:?}");
    assert_eq!(r.stdout(), stdout, "[{reason}] {args:?} was filtered");
}

#[test]
fn container_and_cluster_forms_it_cannot_attest_pass_through() {
    let rows: &[(&str, &[&str])] = &[
        // TTY or detached session, every spelling, every CLI
        (
            "docker exec -t",
            &["docker", "exec", "-t", "box", "find", "src/cmds"],
        ),
        (
            "docker exec -it",
            &["docker", "exec", "-it", "box", "find", "src/cmds"],
        ),
        (
            "docker exec --tty",
            &["docker", "exec", "--tty", "box", "find", "src/cmds"],
        ),
        (
            "docker exec -d",
            &["docker", "exec", "-d", "box", "find", "src/cmds"],
        ),
        (
            "docker exec --detach",
            &["docker", "exec", "--detach", "box", "find", "src/cmds"],
        ),
        (
            "docker exec -di",
            &["docker", "exec", "-di", "box", "find", "src/cmds"],
        ),
        (
            "compose exec -t",
            &["docker", "compose", "exec", "-t", "web", "find", "src/cmds"],
        ),
        (
            "compose exec --tty",
            &[
                "docker", "compose", "exec", "--tty", "web", "find", "src/cmds",
            ],
        ),
        (
            "compose exec -d",
            &["docker", "compose", "exec", "-d", "web", "find", "src/cmds"],
        ),
        (
            "compose exec --detach",
            &[
                "docker", "compose", "exec", "--detach", "web", "find", "src/cmds",
            ],
        ),
        (
            "podman exec -t",
            &["podman", "exec", "-t", "web", "find", "src/cmds"],
        ),
        (
            "podman exec --tty",
            &["podman", "exec", "--tty", "web", "find", "src/cmds"],
        ),
        (
            "podman exec -d",
            &["podman", "exec", "-d", "web", "find", "src/cmds"],
        ),
        (
            "podman exec --detach",
            &["podman", "exec", "--detach", "web", "find", "src/cmds"],
        ),
        (
            "podman exec -itl",
            &["podman", "exec", "-itl", "find", "src/cmds"],
        ),
        (
            "kubectl exec -t",
            &["kubectl", "exec", "-t", "pod", "--", "find", "src/cmds"],
        ),
        (
            "kubectl exec -ti",
            &["kubectl", "exec", "-ti", "pod", "--", "find", "src/cmds"],
        ),
        (
            "kubectl exec --tty",
            &["kubectl", "exec", "--tty", "pod", "--", "find", "src/cmds"],
        ),
        (
            "kubectl exec pod -t",
            &["kubectl", "exec", "pod", "-t", "--", "find", "src/cmds"],
        ),
        (
            "oc exec -t",
            &["oc", "exec", "-t", "pod", "--", "find", "src/cmds"],
        ),
        // an undeclared flag may take a value: the operand is unknown
        (
            "docker global",
            &["docker", "--mystery", "exec", "box", "find", "src/cmds"],
        ),
        (
            "docker exec",
            &["docker", "exec", "--mystery", "box", "find", "src/cmds"],
        ),
        (
            "docker exec short",
            &["docker", "exec", "-Q", "box", "find", "src/cmds"],
        ),
        (
            "compose global",
            &[
                "docker",
                "compose",
                "--mystery",
                "exec",
                "web",
                "find",
                "src/cmds",
            ],
        ),
        (
            "compose exec",
            &[
                "docker",
                "compose",
                "exec",
                "--mystery",
                "web",
                "find",
                "src/cmds",
            ],
        ),
        (
            "podman global",
            &["podman", "--mystery", "exec", "web", "find", "src/cmds"],
        ),
        (
            "podman exec",
            &["podman", "exec", "--mystery", "web", "find", "src/cmds"],
        ),
        (
            "kubectl global",
            &[
                "kubectl",
                "--mystery",
                "exec",
                "pod",
                "--",
                "find",
                "src/cmds",
            ],
        ),
        (
            "kubectl exec",
            &[
                "kubectl",
                "exec",
                "--mystery",
                "pod",
                "--",
                "find",
                "src/cmds",
            ],
        ),
        (
            "kubectl digit run",
            &["kubectl", "exec", "-5", "pod", "--", "find", "src/cmds"],
        ),
        // the inner argv cannot be located
        (
            "kubectl without --",
            &["kubectl", "exec", "pod", "find", "src/cmds"],
        ),
        (
            "kubectl without pod",
            &["kubectl", "exec", "--", "find", "src/cmds"],
        ),
        (
            "kubectl two operands",
            &["kubectl", "exec", "pod", "extra", "--", "find", "src/cmds"],
        ),
        (
            "kubectl not exec",
            &["kubectl", "debug", "pod", "--", "find", "src/cmds"],
        ),
        ("docker exec, no command", &["docker", "exec", "box"]),
        ("docker exec, no container", &["docker", "exec"]),
        (
            "docker not exec",
            &["docker", "run", "img", "find", "src/cmds"],
        ),
        (
            "compose not exec",
            &["docker", "compose", "run", "web", "find", "src/cmds"],
        ),
        (
            "podman not exec",
            &["podman", "run", "img", "find", "src/cmds"],
        ),
        // not exec boundaries, or not one that can be read
        (
            "nix run",
            &["nix", "run", "nixpkgs#findutils", "--", "src/cmds"],
        ),
        ("nix build", &["nix", "build", "."]),
        (
            "nix shell without -c",
            &["nix", "shell", "nixpkgs#findutils"],
        ),
        ("nix develop without -c", &["nix", "develop", ".#ci"]),
        (
            "nix -c before subcommand",
            &["nix", "-c", "find", "src/cmds"],
        ),
        (
            "nix --command= attached",
            &["nix", "shell", "p", "--command=sh", "find", "src/cmds"],
        ),
        (
            "nix -c not last in cluster",
            &["nix", "shell", "p", "-ci", "find", "src/cmds"],
        ),
        (
            "nix --",
            &["nix", "shell", "p", "--", "-c", "find", "src/cmds"],
        ),
        ("nix eval", &["nix", "eval", "-c", "find"]),
    ];
    for (reason, args) in rows {
        assert_passthrough(reason, args);
    }
}

#[test]
fn inner_flags_that_change_the_output_shape_pass_through() {
    // Every action of find_cmd::VERBATIM_ACTIONS.
    for action in [
        &["-exec", "ls", "{}", "+"][..],
        &["-execdir", "ls", "{}", "+"],
        &["-ok", "ls", "{}", ";"],
        &["-okdir", "ls", "{}", ";"],
        &["-delete"],
        &["-print"],
        &["-print0"],
        &["-printf", "%p\\n"],
        &["-fprint", "out"],
        &["-fprint0", "out"],
        &["-fprintf", "out", "%p"],
        &["-ls"],
        &["-fls", "out"],
    ] {
        let mut args = vec!["docker", "exec", "box", "find", "src/cmds"];
        args.extend_from_slice(action);
        assert_passthrough(action[0], &args);
    }
    // Every grep shape flag, file list, help and version request, short and long.
    for flag in [
        "-b",
        "--byte-offset",
        "-c",
        "--count",
        "-T",
        "--initial-tab",
        "-Z",
        "--null",
        "-z",
        "--null-data",
        "-o",
        "--only-matching",
        "-q",
        "--quiet",
        "--silent",
        "-l",
        "--files-with-matches",
        "-L",
        "--files-without-match",
        "--help",
        "-V",
        "--version",
        "-cn",
        "-nc",
    ] {
        assert_passthrough_of(
            GREP,
            flag,
            &[
                "kubectl", "exec", "pod", "--", "grep", "-rn", flag, "x", "src",
            ],
        );
    }
    // The premise of the rows below: without a shape flag, the same stdout is filtered.
    for engine in [&["grep", "-rn"][..], &["rg", "-n"]] {
        let mut args = vec!["kubectl", "exec", "pod", "--"];
        args.extend_from_slice(engine);
        args.extend(["x", "src"]);
        let r = run(Stub::printing("kubectl", GREP), &args, None);
        assert_ne!(r.stdout(), GREP, "{args:?} should be filtered");
    }
    // Every rg shape flag, file list, help and version request.
    for flag in [
        "-b",
        "--byte-offset",
        "--column",
        "-c",
        "--count",
        "--count-matches",
        "--json",
        "-0",
        "--null",
        "--null-data",
        "-o",
        "--only-matching",
        "--passthru",
        "-q",
        "--quiet",
        "--vimgrep",
        "--files",
        "-l",
        "--files-with-matches",
        "--files-without-match",
        "-h",
        "--help",
        "-V",
        "--version",
    ] {
        assert_passthrough_of(
            GREP,
            flag,
            &["kubectl", "exec", "pod", "--", "rg", "-n", flag, "x", "src"],
        );
    }
}

#[test]
fn inner_commands_without_a_faithful_filter_pass_through() {
    for inner in [
        &["git", "log"][..],
        &["git", "diff"],
        &["git", "status"],
        &["ls", "-la"],
        &["cat", "f"],
        &["journalctl", "-n", "400"],
        &["cargo", "test"],
        &["/usr/local/bin/mytool", "find"],
    ] {
        let mut args = vec!["kubectl", "exec", "pod", "--"];
        args.extend_from_slice(inner);
        assert_passthrough(inner[0], &args);
    }
    assert_passthrough(
        "nix cargo",
        &["nix", "shell", "nixpkgs#cargo", "-c", "cargo", "build"],
    );
}

#[test]
fn ansible_forms_it_cannot_attest_pass_through() {
    let rows: &[(&str, &[&str])] = &[
        ("no -a", &["ansible", "all", "-m", "ping"]),
        (
            "module copy",
            &["ansible", "all", "-m", "copy", "-a", "src=a dest=b"],
        ),
        (
            "module long spelling",
            &[
                "ansible",
                "all",
                "--module-name",
                "copy",
                "-a",
                "find src/cmds",
            ],
        ),
        (
            "free-form parameter",
            &["ansible", "all", "-a", "chdir=/srv find src/cmds"],
        ),
        ("-o", &["ansible", "all", "-o", "-a", "find src/cmds"]),
        (
            "--one-line",
            &["ansible", "all", "--one-line", "-a", "find src/cmds"],
        ),
        (
            "-t",
            &["ansible", "all", "-t", "out", "-a", "find src/cmds"],
        ),
        (
            "--tree",
            &["ansible", "all", "--tree", "out", "-a", "find src/cmds"],
        ),
        ("-B", &["ansible", "all", "-B", "30", "-a", "find src/cmds"]),
        (
            "--background",
            &[
                "ansible",
                "all",
                "--background",
                "30",
                "-a",
                "find src/cmds",
            ],
        ),
        ("-C", &["ansible", "all", "-C", "-a", "find src/cmds"]),
        (
            "--check",
            &["ansible", "all", "--check", "-a", "find src/cmds"],
        ),
        (
            "--list-hosts",
            &["ansible", "all", "--list-hosts", "-a", "find src/cmds"],
        ),
        (
            "--syntax-check",
            &["ansible", "all", "--syntax-check", "-a", "find src/cmds"],
        ),
        (
            "undeclared flag",
            &["ansible", "all", "--mystery", "-a", "find src/cmds"],
        ),
        (
            "abbreviated long flag",
            &["ansible", "all", "--arg", "find src/cmds"],
        ),
        ("unfiltered inner", &["ansible", "all", "-a", "uptime"]),
    ];
    for (reason, args) in rows {
        assert_passthrough(reason, args);
    }
}

/// Every character a remote shell would do more with than split words on.
const SHELL_SYNTAX: &[&str] = &[
    ";", "&", "|", "<", ">", "(", ")", "$", "`", "\\", "\"", "'", "*", "?", "[", "]", "{", "}",
    "#", "!", "\n", "\r",
];

#[test]
fn ansible_remote_strings_with_shell_syntax_pass_through() {
    for c in SHELL_SYNTAX {
        let remote = format!("find src/cmds{c}x");
        assert_passthrough(
            &format!("{c:?}"),
            &["ansible", "all", "-m", "shell", "-a", &remote],
        );
    }
}

#[test]
fn ssh_forms_it_cannot_attest_stay_on_the_ssh_filter() {
    // What the ssh TOML filter prints for this stub output, with no boundary involved.
    let baseline = run(Stub::printing("ssh", FIND), &["ssh", "box", "uptime"], None).stdout();
    assert!(!is_grouped_find(&baseline));
    let check = |reason: &str, args: &[&str]| {
        let r = run(Stub::printing("ssh", FIND), args, None);
        assert_eq!(r.argv, rest(args), "[{reason}] argv changed for {args:?}");
        assert_eq!(
            r.stdout(),
            baseline,
            "[{reason}] {args:?} left the ssh filter"
        );
    };
    let rows: &[(&str, &[&str])] = &[
        // sessions with nothing to filter, or a terminal stream, or no connection
        ("-t", &["ssh", "-t", "box", "find", "src/cmds"]),
        ("-tt", &["ssh", "-tt", "box", "find", "src/cmds"]),
        ("-vt cluster", &["ssh", "-vt", "box", "find", "src/cmds"]),
        ("-N", &["ssh", "-N", "box", "find", "src/cmds"]),
        ("-f", &["ssh", "-f", "box", "find", "src/cmds"]),
        ("-s", &["ssh", "-s", "box", "sftp"]),
        ("-O", &["ssh", "-O", "check", "box", "find", "src/cmds"]),
        ("-W", &["ssh", "-W", "h:22", "box", "find", "src/cmds"]),
        ("-G", &["ssh", "-G", "box", "find", "src/cmds"]),
        ("-Q", &["ssh", "-Q", "cipher", "box", "find", "src/cmds"]),
        ("-V", &["ssh", "-V", "box", "find", "src/cmds"]),
        // options read again after the destination
        ("host -t", &["ssh", "box", "-t", "find", "src/cmds"]),
        ("host -p", &["ssh", "box", "-p", "22", "find", "src/cmds"]),
        // undeclared flags
        (
            "undeclared short",
            &["ssh", "-Z", "box", "find", "src/cmds"],
        ),
        (
            "undeclared long",
            &["ssh", "--mystery", "box", "find", "src/cmds"],
        ),
        // nothing to run, or nothing filtered
        ("no command", &["ssh", "box"]),
        ("unfiltered inner", &["ssh", "box", "git", "log"]),
        (
            "glob in a separate word",
            &["ssh", "box", "find", "src/cmds", "-name", "*.rs"],
        ),
    ];
    for (reason, args) in rows {
        check(reason, args);
    }
    for c in SHELL_SYNTAX {
        let remote = format!("find src/cmds{c}x");
        check(&format!("{c:?}"), &["ssh", "box", &remote]);
    }
}

#[test]
fn a_non_utf8_argument_passes_through() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().expect("tempdir");
    let stub = dir.path().join("docker");
    let fixture = dir.path().join("stdout.txt");
    std::fs::write(&fixture, FIND).expect("write fixture");
    std::fs::write(&stub, format!("#!/bin/sh\ncat {}\n", shell_quote(&fixture))).expect("stub");
    let mut perms = std::fs::metadata(&stub).expect("stat").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&stub, perms).expect("chmod");
    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = common::rtk_command()
        .env("PATH", path)
        .current_dir(dir.path())
        .args(["docker", "exec", "box", "find"])
        .arg(std::ffi::OsStr::from_bytes(b"src/\xffcmds"))
        .output()
        .expect("spawn rtk");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), FIND);
}

#[test]
fn a_filtered_form_never_prints_more_than_the_tool() {
    // Two matches: the grouped form would be longer, so the guard keeps the raw lines.
    let small = "src/a.rs:1:LazyLock<Regex>\nsrc/b.rs:2:LazyLock<Regex>\n";
    let args = [
        "kubectl", "exec", "pod", "--", "grep", "-rn", "LazyLock", "src",
    ];
    let r = run(Stub::printing("kubectl", small), &args, None);
    assert_eq!(r.stdout(), small);
}

// ── the hook rewrites what the runner filters, and nothing else ─────────

fn rewrite(cmd: &str) -> Option<String> {
    let out = common::rtk_command()
        .args(["rewrite", cmd])
        .output()
        .expect("spawn rtk rewrite");
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

#[test]
fn the_hook_rewrites_only_filtered_boundaries() {
    for cmd in [
        "kubectl exec -n prod pod -- find /app",
        "oc exec pod -- grep -rn foo .",
        "docker compose exec -T web find .",
        "podman exec web find /bin",
        "nix shell nixpkgs#findutils -c find src",
        "ansible all -m raw -a 'find /etc'",
    ] {
        assert_eq!(rewrite(cmd), Some(format!("rtk {cmd}")), "{cmd}");
    }
    for cmd in [
        "kubectl exec -it pod -- find /app",
        "kubectl exec pod -- cargo test",
        "nix shell nixpkgs#cargo -c cargo build",
        "nix run . -- find .",
        "ansible all -m ping",
    ] {
        assert_eq!(rewrite(cmd), None, "{cmd} must not be rewritten");
    }
}
