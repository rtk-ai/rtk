//! `rtk rewrite` must leave a pipeline alone.
//!
//! Rewriting a stage replaces the raw stream its consumer reads with RTK's
//! summary, so `ls /etc | head -3` keeps three different entries and
//! `ps aux | grep -c python` reports a different count — with no error
//! anywhere to notice. Exit 1 is the contract's "pass through unchanged"
//! answer, so every delegate already handles it.
mod common;

#[test]
fn piped_commands_pass_through_unchanged() {
    for command in [
        "ls /etc | head -3",
        "git log | head -5",
        "ps aux | grep nginx",
        "ls /etc | wc -l",
        "cargo test |& tail -5",
        "bash -c 'ls /etc | head -3'",
    ] {
        let output = common::rtk_command()
            .args(["rewrite", "--", command])
            .output()
            .expect("run rtk rewrite");
        assert_eq!(output.status.code(), Some(1), "{command}: {output:?}");
        assert!(output.stdout.is_empty(), "{command}: {output:?}");
    }
}

#[test]
fn chains_still_rewrite_each_command() {
    // `&&` is not a pipe: each command's output still goes to the terminal, so
    // the decision boundary is the pipe, not compound syntax in general.
    let output = common::rtk_command()
        .args(["rewrite", "--", "ls /etc && ls /tmp"])
        .output()
        .expect("run rtk rewrite");
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "rtk ls /etc && rtk ls /tmp",
        "{output:?}"
    );
}

#[test]
fn plain_commands_still_rewrite() {
    let output = common::rtk_command()
        .args(["rewrite", "--", "ls -la /etc"])
        .output()
        .expect("run rtk rewrite");
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "rtk ls -la /etc",
        "{output:?}"
    );
}
