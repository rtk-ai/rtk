//! Period headings describe the bucket count in a user's gain report.

mod common;

#[test]
fn gain_headings_use_singular_and_plural_period_names() {
    let home = common::tempdir();
    let database = home.path().join("gain.db");
    let mut command = common::rtk_command();
    command
        .current_dir(home.path())
        .env("RTK_DB_PATH", &database)
        .args(["gain", "--all"]);
    assert!(command.output().unwrap().status.success());

    let conn = rusqlite::Connection::open(database).unwrap();
    let insert = |date: &str| {
        conn.execute(
            "INSERT INTO commands (timestamp, original_cmd, rtk_cmd, input_tokens,
                 output_tokens, saved_tokens, savings_pct, exec_time_ms)
             VALUES (?1, 'git status', 'rtk git status', 100, 20, 80, 80.0, 5)",
            [date],
        )
        .unwrap();
    };
    let mut headings = || {
        let output = command.output().unwrap();
        assert!(output.status.success(), "{:?}", output);
        String::from_utf8(output.stdout).unwrap()
    };

    insert("2026-01-01T12:00:00Z");
    let report = headings();
    assert!(report.contains("Daily Breakdown (1 day)"), "{report}");
    assert!(report.contains("Weekly Breakdown (1 week)"), "{report}");
    assert!(report.contains("Monthly Breakdown (1 month)"), "{report}");

    insert("2026-02-05T12:00:00Z");
    let report = headings();
    assert!(report.contains("Daily Breakdown (2 days)"), "{report}");
    assert!(report.contains("Weekly Breakdown (2 weeks)"), "{report}");
    assert!(report.contains("Monthly Breakdown (2 months)"), "{report}");
}
