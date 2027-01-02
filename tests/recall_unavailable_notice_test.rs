//! #5107: when the recall store cannot be opened (a sandbox that cannot write the
//! data folder), a truncated result loses its `rtk recall` hint. The agent must be
//! told why, not left with a cut it cannot recover.

mod common;

const NOTICE: &str = "[rtk] recall store unavailable";

fn rtk_grep_with_recall_db(
    dir: &std::path::Path,
    recall_db: &std::path::Path,
    files: &[&str],
) -> std::process::Output {
    let lines: String = (1..=500).map(|i| format!("{i}\n")).collect();
    let mut cmd = common::rtk_command();
    cmd.env("LC_ALL", "C")
        .env("RTK_RECALL_DB", recall_db)
        .args(["grep", "-n", "1"]);
    for file in files {
        let path = dir.join(file);
        std::fs::write(&path, &lines).expect("write the searched file");
        cmd.arg(path);
    }
    cmd.output().expect("run rtk grep")
}

/// A store path that cannot be created: its parent is a regular file.
fn unusable_store(dir: &std::path::Path) -> std::path::PathBuf {
    let blocker = dir.join("blocker");
    std::fs::write(&blocker, "a file where the store's directory should be").expect("write");
    blocker.join("recall.db")
}

#[test]
fn a_cut_the_store_cannot_hold_says_why_on_stderr() {
    let dir = common::tempdir();
    let out = rtk_grep_with_recall_db(dir.path(), &unusable_store(dir.path()), &["big.txt"]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("more in"),
        "expected a capped listing: {stdout:?}"
    );
    assert!(!stdout.contains("rtk recall"), "{stdout:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.matches(NOTICE).count(), 1, "{stderr:?}");
    assert!(stderr.contains("rtk bypass"), "{stderr:?}");
}

#[test]
fn a_cut_the_store_holds_prints_no_notice() {
    let dir = common::tempdir();
    let out = rtk_grep_with_recall_db(dir.path(), &dir.path().join("recall.db"), &["big.txt"]);

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("hidden: rtk recall"), "{stdout:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains(NOTICE), "{stderr:?}");
}

#[test]
fn two_cuts_in_one_run_print_one_notice() {
    let dir = common::tempdir();
    let out = rtk_grep_with_recall_db(
        dir.path(),
        &unusable_store(dir.path()),
        &["big.txt", "big2.txt"],
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.matches("more in").count(), 2, "{stdout:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.matches(NOTICE).count(), 1, "{stderr:?}");
}

#[test]
fn the_notice_names_the_underlying_cause() {
    let dir = common::tempdir();
    let store = dir.path().join("recall.db");
    std::fs::write(&store, "not a database ".repeat(100)).expect("write");
    let out = rtk_grep_with_recall_db(dir.path(), &store, &["big.txt"]);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(NOTICE), "{stderr:?}");
    assert!(stderr.contains("file is not a database"), "{stderr:?}");
}

/// The filter falls back to the full output when it gets no hint, so the notice
/// must not say that something was cut.
#[cfg(unix)]
#[test]
fn a_full_output_is_not_reported_as_cut() {
    let dir = common::tempdir();
    let listed = dir.path().join("d1");
    std::fs::create_dir(&listed).expect("create d1");
    for i in 0..300 {
        std::fs::write(listed.join(format!("f{i}")), "x").expect("write");
    }
    for (args, code) in [(&["d1"][..], 0), (&["d1", "nonexistent"][..], 1)] {
        let out = common::rtk_command()
            .current_dir(dir.path())
            .env("LC_ALL", "C")
            .env("RTK_RECALL_DB", unusable_store(dir.path()))
            .args(["du", "-a"])
            .args(args)
            .output()
            .expect("run rtk du");

        assert_eq!(out.status.code(), Some(code), "{args:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(stdout.matches("d1/f").count(), 300, "{stdout}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("output cut"), "{stderr:?}");
    }
}
