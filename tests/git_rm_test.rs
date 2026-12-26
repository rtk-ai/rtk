//! `rtk git rm` removes exactly what git removes, folds git's `rm '<path>'` lines into one line
//! per directory run, and hands every other output through byte-identical to git.

use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

mod common;

const FILES: &[&str] = &[
    "-r",
    "README.md",
    "docs/my notes.md",
    "docs/\u{e9}t\u{e9}.md",
    "src/cmds/alpha.rs",
    "src/cmds/beta.rs",
    "src/cmds/gamma.rs",
    "src/lib.rs",
];

fn git(repo: &Path) -> Command {
    let mut cmd = common::native_command("git");
    common::isolate_git(&mut cmd);
    cmd.current_dir(repo);
    cmd
}

fn rtk_git(repo: &Path) -> Command {
    let mut cmd = common::rtk_command();
    common::isolate_git(&mut cmd);
    cmd.env("RTK_NO_TRACK", "1").current_dir(repo).arg("git");
    cmd
}

fn repo_with(files: &[OsString]) -> tempfile::TempDir {
    let repo = common::temp_git_repo();
    for file in files {
        let path = repo.path().join(file);
        std::fs::create_dir_all(path.parent().expect("a file has a parent")).expect("create dir");
        std::fs::write(path, "x").expect("write file");
    }
    for args in [
        &["add", "."][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "files",
        ],
    ] {
        let out = git(repo.path()).args(args).output().expect("run git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }
    repo
}

/// The index and what differs between it and the work tree.
fn state(repo: &Path) -> (Vec<u8>, Vec<u8>) {
    let read = |args: &[&str]| git(repo).args(args).output().expect("run git").stdout;
    (
        read(&["ls-files", "--stage"]),
        read(&["status", "--porcelain", "-uall"]),
    )
}

/// Runs `args` natively and through rtk, each in a repository of its own, and checks that both
/// exit alike and leave the same files behind.
fn native_and_rtk(files: &[OsString], args: &[OsString]) -> (Output, Output) {
    let [native, rtk] = [git, rtk_git].map(|command: fn(&Path) -> Command| {
        let repo = repo_with(files);
        let out = command(repo.path()).args(args).output().expect("run rm");
        (out, state(repo.path()))
    });
    assert_eq!(rtk.1, native.1, "{args:?} leaves the same files behind");
    assert_eq!(rtk.0.status.code(), native.0.status.code(), "{args:?}");
    assert_eq!(rtk.0.stderr, native.0.stderr, "{args:?}");
    (native.0, rtk.0)
}

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

/// Expands a folded output back into git's lines.
fn unfold(folded: &str) -> String {
    let mut lines = String::new();
    for line in folded.lines() {
        match line.split_once('{') {
            Some((dir, names)) => {
                for name in names.strip_suffix("}'").expect("closing brace").split(',') {
                    lines.push_str(&format!("{dir}{name}'\n"));
                }
            }
            None => lines.push_str(&format!("{line}\n")),
        }
    }
    lines
}

#[test]
fn removal_folds_and_every_removed_path_rebuilds() {
    for args in [
        &["rm", "-r", "."][..],
        &["rm", "-rf", "--", "src", "-r"],
        &["rm", "-r", "--cached", "src"],
        &["rm", "-r", "--dry-run", "src"],
        &["-c", "core.quotePath=false", "rm", "-r", "src"],
    ] {
        let (native, rtk) = native_and_rtk(&os(FILES), &os(args));
        assert!(rtk.status.success(), "{args:?}: {rtk:?}");
        let native = String::from_utf8(native.stdout).expect("utf-8 output");
        let folded = String::from_utf8(rtk.stdout).expect("utf-8 fold");
        assert!(
            folded.contains("rm 'src/cmds/{alpha.rs,beta.rs,gamma.rs}'\n"),
            "{args:?}:\n{folded}"
        );
        assert_eq!(unfold(&folded), native, "{args:?}:\n{folded}");
    }
}

#[test]
fn other_outputs_are_byte_identical_to_git() {
    for args in [
        &["rm", "README.md"][..],
        &["rm", "--", "-r"],
        &["rm", "-r", "-q", "src"],
        &["rm", "--ignore-unmatch", "absent.rs"],
        &["rm", "absent.rs"],
        &["rm", "src"],
        &["rm"],
        &["rm", "-h"],
        &["rm", "-r", "--no-such-flag", "src"],
    ] {
        let (native, rtk) = native_and_rtk(&os(FILES), &os(args));
        assert_eq!(rtk.stdout, native.stdout, "{args:?}");
    }
    let looks_folded = ["src/a", "src/b", "src/c,d", "src/{a,b}"];
    let (native, rtk) = native_and_rtk(&os(&looks_folded), &os(&["rm", "-r", "src"]));
    assert_eq!(rtk.stdout, native.stdout);
}

/// #3025: rtk aborts on an argument that is not UTF-8, and the file would stay.
#[cfg(target_os = "linux")]
#[test]
fn a_path_that_is_not_utf8_is_still_removed() {
    use std::os::unix::ffi::OsStringExt;

    let name = OsString::from_vec(b"caf\xe9.txt".to_vec());
    let (native, rtk) = native_and_rtk(std::slice::from_ref(&name), &["rm".into(), name.clone()]);
    assert!(rtk.status.success(), "{rtk:?}");
    assert_eq!(rtk.stdout, native.stdout);
}

#[test]
fn paths_from_stdin_still_reach_git() {
    let repo = repo_with(&os(FILES));
    let mut child = rtk_git(repo.path())
        .args(["rm", "--pathspec-from-file=-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("rtk git rm");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(b"README.md\nsrc/lib.rs\n")
        .expect("write the path list");
    let out = child.wait_with_output().expect("rtk git rm");
    assert_eq!(out.stdout, b"rm 'README.md'\nrm 'src/lib.rs'\n");
    assert!(!repo.path().join("README.md").exists());
}
