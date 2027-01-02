use std::path::Path;
use tempfile::TempDir;

mod common;

fn run_rtk(args: &[&str], home: &Path, db: &Path) -> std::process::Output {
    let mut cmd = common::rtk_command();
    cmd.args(args)
        .current_dir(home)
        .env("HOME", home)
        .env("RTK_DB_PATH", db)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("XDG_DATA_HOME", home.join(".local").join("share"))
        .env("LC_ALL", "C");
    cmd.output().expect("spawn rtk")
}

fn meta_calls(db: &Path, name: &str) -> i64 {
    let conn = rusqlite::Connection::open(db).expect("open the tracking database");
    conn.query_row(
        "SELECT COALESCE(SUM(calls), 0) FROM engine_attribution
         WHERE site = 'cli' AND kind = 'meta' AND name = ?1",
        [name],
        |row| row.get(0),
    )
    .expect("count meta calls")
}

fn fresh_home() -> (TempDir, std::path::PathBuf) {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).expect("create home");
    (tmp, home)
}

#[test]
fn test_rtk_commands_are_counted_once_per_run() {
    let (_tmp, home) = fresh_home();
    let db = home.join("rtk.db");

    for _ in 0..2 {
        let out = run_rtk(&["gain"], &home, &db);
        assert!(out.status.success(), "rtk gain failed: {out:?}");
    }
    let verify = run_rtk(&["verify"], &home, &db);
    run_rtk(&["init", "--show"], &home, &db);

    assert_eq!(meta_calls(&db, "gain"), 2);
    assert_eq!(meta_calls(&db, "verify"), 1, "rtk verify: {verify:?}");
    assert_eq!(meta_calls(&db, "init"), 0);
}

#[test]
fn test_a_read_only_command_creates_no_database() {
    let (_tmp, home) = fresh_home();
    let db = home.join("rtk.db");

    for args in [&["init", "--show"][..], &["verify"][..]] {
        run_rtk(args, &home, &db);
        assert!(!db.exists(), "rtk {args:?} created the tracking database");
    }
}

#[test]
fn test_a_database_that_cannot_be_opened_changes_nothing() {
    let (_tmp, home) = fresh_home();
    let missing = home.join("missing.db");
    let broken = home.join("broken.db");
    std::fs::write(&broken, "not a sqlite database").expect("write a broken database");

    let expected = run_rtk(&["verify"], &home, &missing);
    let actual = run_rtk(&["verify"], &home, &broken);

    assert_eq!(actual.status, expected.status);
    assert_eq!(actual.stdout, expected.stdout);
    assert_eq!(actual.stderr, expected.stderr);
    assert_eq!(
        std::fs::read_to_string(&broken).expect("read the broken database"),
        "not a sqlite database"
    );
}

#[cfg(unix)]
#[test]
fn forget_is_quiet_about_missing_history_sidecars() {
    let (_tmp, home) = fresh_home();
    let out = run_rtk(&["telemetry", "forget"], &home, &home.join("rtk.db"));
    assert!(out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("could not delete"), "{stderr}");
}

#[cfg(target_os = "linux")]
#[test]
fn forget_clears_orphaned_history_sidecars_without_touching_other_logs() {
    let (_tmp, home) = fresh_home();
    let dir = home.join(".local/share/rtk");
    std::fs::create_dir_all(&dir).unwrap();
    for file in ["history.db-wal", "history.db-shm", "other.db-wal"] {
        std::fs::write(dir.join(file), b"retain only unrelated data").unwrap();
    }

    let out = run_rtk(&["telemetry", "forget"], &home, &home.join("rtk.db"));
    assert!(out.status.success(), "{out:?}");
    assert!(!dir.join("history.db-wal").exists());
    assert!(!dir.join("history.db-shm").exists());
    assert_eq!(
        std::fs::read(dir.join("other.db-wal")).unwrap(),
        b"retain only unrelated data"
    );
}
