use std::path::Path;
use std::process::Output;

mod common;

fn git(repo: &Path, args: &[&str]) -> Output {
    let mut cmd = common::native_command("git");
    common::isolate_git(&mut cmd);
    cmd.env("LC_ALL", "C")
        .current_dir(repo)
        .args(args)
        .output()
        .expect("git")
}

fn rtk(repo: &Path, args: &[&str]) -> Output {
    common::rtk_command()
        .env("RTK_NO_TRACK", "1")
        .env("LC_ALL", "C")
        .current_dir(repo)
        .args(["git", "stash"])
        .args(args)
        .output()
        .expect("rtk git stash")
}

fn repo_with_modified_files() -> tempfile::TempDir {
    let repo = common::temp_git_repo();
    std::fs::write(repo.path().join("a"), "one\n").expect("write a");
    std::fs::write(repo.path().join("b"), "two\n").expect("write b");
    assert!(git(repo.path(), &["add", "a", "b"]).status.success());
    assert!(
        git(repo.path(), &["commit", "-q", "-m", "add a and b"])
            .status
            .success()
    );
    std::fs::write(repo.path().join("a"), "one-mod\n").expect("modify a");
    std::fs::write(repo.path().join("b"), "two-mod\n").expect("modify b");
    repo
}

fn git_stdout(repo: &Path, args: &[&str]) -> String {
    let out = git(repo, args);
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn unknown_stash_subcommand_matches_git_and_does_not_stash() {
    let repo = repo_with_modified_files();

    for args in [&["a"][..], &["foo"], &["-"], &[""]] {
        let native = git(repo.path(), &[&["stash"], args].concat());
        let actual = rtk(repo.path(), args);

        assert_eq!(native.status.code(), Some(128), "{args:?}");
        assert_eq!(actual.status.code(), native.status.code(), "{args:?}");
        assert_eq!(
            String::from_utf8_lossy(&actual.stdout),
            String::from_utf8_lossy(&native.stdout),
            "{args:?}"
        );
        let stderr = String::from_utf8_lossy(&actual.stderr);
        assert_eq!(stderr, String::from_utf8_lossy(&native.stderr), "{args:?}");
        assert!(
            stderr.contains("subcommand wasn't specified"),
            "{args:?}: {stderr:?}"
        );
        assert!(!stderr.contains("pathspec"), "{args:?}: {stderr:?}");
    }

    assert_eq!(git_stdout(repo.path(), &["stash", "list"]).trim(), "");
    let status = git_stdout(repo.path(), &["status", "--short"]);
    assert!(
        status.contains(" M a"),
        "a must remain modified: {status:?}"
    );
    assert!(
        status.contains(" M b"),
        "b must remain modified: {status:?}"
    );
}

#[test]
fn implicit_push_flags_reject_bare_positional_like_git() {
    let repo = repo_with_modified_files();

    for args in [&["-u", "a"][..], &["-m", "msg", "a"]] {
        let native = git(repo.path(), &[&["stash"], args].concat());
        let actual = rtk(repo.path(), args);

        assert_eq!(native.status.code(), Some(128), "{args:?}");
        assert_eq!(actual.status.code(), native.status.code(), "{args:?}");
        let stderr = String::from_utf8_lossy(&actual.stderr);
        assert!(
            stderr.contains("subcommand wasn't specified"),
            "{args:?}: {stderr:?}"
        );
        assert!(!stderr.contains("pathspec"), "{args:?}: {stderr:?}");
    }

    assert_eq!(git_stdout(repo.path(), &["stash", "list"]).trim(), "");
    let status = git_stdout(repo.path(), &["status", "--short"]);
    assert!(
        status.contains(" M a"),
        "a must remain modified: {status:?}"
    );
    assert!(
        status.contains(" M b"),
        "b must remain modified: {status:?}"
    );
}

#[test]
fn valid_stash_forms_continue_working() {
    let repo = repo_with_modified_files();
    std::fs::write(repo.path().join("u.txt"), "untracked\n").expect("write u.txt");

    // Bare `git stash`
    let out = rtk(repo.path(), &[]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok stashed");
    assert_eq!(
        git_stdout(repo.path(), &["status", "--short"]).trim(),
        "?? u.txt"
    );
    assert_eq!(rtk(repo.path(), &["pop"]).status.code(), Some(0));

    // `git stash -u` includes untracked files
    assert_eq!(rtk(repo.path(), &["-u"]).status.code(), Some(0));
    assert_eq!(git_stdout(repo.path(), &["status", "--short"]).trim(), "");
    assert_eq!(rtk(repo.path(), &["pop"]).status.code(), Some(0));
    assert!(repo.path().join("u.txt").exists());

    // `git stash -m "msg"` sets the message
    assert_eq!(
        rtk(repo.path(), &["-m", "custom message"]).status.code(),
        Some(0)
    );
    let list = rtk(repo.path(), &["list"]);
    assert_eq!(list.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&list.stdout).contains("custom message"),
        "list stdout: {:?}",
        String::from_utf8_lossy(&list.stdout)
    );
    assert_eq!(rtk(repo.path(), &["drop"]).status.code(), Some(0));
    assert_eq!(git_stdout(repo.path(), &["stash", "list"]).trim(), "");

    // Re-modify a and b, then `git stash -- a` stashes only a
    std::fs::write(repo.path().join("a"), "one-mod\n").expect("modify a");
    std::fs::write(repo.path().join("b"), "two-mod\n").expect("modify b");
    assert_eq!(rtk(repo.path(), &["--", "a"]).status.code(), Some(0));
    let status = git_stdout(repo.path(), &["status", "--short"]);
    assert!(!status.contains(" M a"), "a should be stashed: {status:?}");
    assert!(
        status.contains(" M b"),
        "b should remain modified: {status:?}"
    );
    assert_eq!(rtk(repo.path(), &["pop"]).status.code(), Some(0));

    // `git stash push a` stashes only a
    assert_eq!(rtk(repo.path(), &["push", "a"]).status.code(), Some(0));
    let status = git_stdout(repo.path(), &["status", "--short"]);
    assert!(!status.contains(" M a"), "a should be stashed: {status:?}");
    assert!(
        status.contains(" M b"),
        "b should remain modified: {status:?}"
    );
    assert_eq!(rtk(repo.path(), &["pop"]).status.code(), Some(0));
}
