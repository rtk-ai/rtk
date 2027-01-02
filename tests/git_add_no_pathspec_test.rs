//! Bare `rtk git add` must behave like git: no pathspec is a no-op, not `git add .`.
//!
//! #3408: the git wrapper injected a `.` pathspec when none was given, staging the
//! whole working tree (including untracked files) from a command git treats as a no-op.

use std::path::Path;
use std::process::{Command, Output};

mod common;

fn git(repo: &Path) -> Command {
    let mut cmd = common::native_command("git");
    common::isolate_git(&mut cmd);
    cmd.current_dir(repo);
    cmd
}

fn staged(repo: &Path) -> String {
    let out = git(repo)
        .args(["diff", "--cached", "--name-only"])
        .output()
        .expect("git diff --cached --name-only");
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout)
        .expect("utf-8")
        .trim()
        .to_string()
}

fn run_rtk(repo: &Path, args: &[&str]) -> Output {
    common::rtk_command()
        .env("RTK_NO_TRACK", "1")
        .current_dir(repo)
        .args(args)
        .output()
        .expect("run rtk")
}

#[test]
fn bare_git_add_is_a_noop_like_git() {
    let repo = common::temp_git_repo();
    std::fs::write(repo.path().join("untracked.env"), "secret=1\n").expect("write untracked file");

    let out = run_rtk(repo.path(), &["git", "add"]);
    assert_eq!(out.status.code(), Some(0), "rtk git add: {out:?}");
    assert_eq!(
        staged(repo.path()),
        "",
        "bare rtk git add staged files: {out:?}"
    );
    assert!(out.stdout.is_empty(), "unexpected stdout: {out:?}");
}

#[test]
fn git_add_with_pathspec_still_stages_the_file() {
    let repo = common::temp_git_repo();
    std::fs::write(repo.path().join("tracked.txt"), "hello\n").expect("write file");

    let out = run_rtk(repo.path(), &["git", "add", "tracked.txt"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "rtk git add tracked.txt: {out:?}"
    );
    assert_eq!(staged(repo.path()), "tracked.txt");
}
