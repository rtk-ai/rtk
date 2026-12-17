//! Session adoption and discover must agree on what actually ran through RTK.
use std::fs;

mod common;

#[test]
fn session_uses_the_same_evidence_as_discover() {
    let root = common::tempdir();
    let claude = root.path().join("claude");
    let project = claude.join("projects/example");
    let db = root.path().join("history.db");
    fs::create_dir_all(&project).unwrap();
    let commands = [
        "git status",
        "cargo test",
        "git diff",
        "rtk git log -1",
        "rtk bypass git status",
    ];
    let mut transcript = String::new();
    for (i, cmd) in commands.iter().enumerate() {
        let row = serde_json::json!({"type":"assistant","message":{"content":[
            {"type":"tool_use","name":"Bash","id":format!("t{i}"),"input":{"command":cmd}}
        ]}});
        transcript.push_str(&format!("{row}\n"));
    }
    fs::write(project.join("example.jsonl"), transcript).unwrap();

    let run_with_db = |args: &[&str], history: &std::path::Path| {
        let out = common::rtk_command()
            .args(args)
            .env("CLAUDE_CONFIG_DIR", &claude)
            .env("RTK_DB_PATH", history)
            .output()
            .expect("run rtk");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let run = |args: &[&str]| run_with_db(args, &db);
    let check = |covered: usize, estimated: usize| {
        let discover: serde_json::Value =
            serde_json::from_str(&run(&["discover", "--all", "-f", "json"])).unwrap();
        assert_eq!(discover["total_commands"], 5);
        assert_eq!(discover["already_rtk"], covered);
        assert_eq!(discover["already_rtk_estimated"], estimated);
        let session = run(&["session"]);
        let percent = covered * 100 / 5;
        let row = session
            .lines()
            .find(|line| line.starts_with("example "))
            .expect("session row");
        assert_eq!(
            row.contains(&format!("~{percent}%")),
            estimated > 0,
            "{row}"
        );
        assert!(
            session.contains(&format!("Average adoption: {percent}%")),
            "{session}"
        );
        assert_eq!(
            session.contains("Estimated from current hook settings:"),
            estimated > 0,
            "{session}"
        );
    };

    run(&["session"]);
    assert!(
        !db.exists(),
        "reading session adoption created a new tracking database"
    );
    let legacy = root.path().join("legacy.db");
    rusqlite::Connection::open(&legacy)
        .unwrap()
        .execute_batch("CREATE TABLE commands(id INTEGER PRIMARY KEY); PRAGMA user_version = 1;")
        .unwrap();
    let before = fs::read(&legacy).unwrap();
    assert!(run_with_db(&["session"], &legacy).contains("Average adoption: 20%"));
    assert_eq!(
        fs::read(&legacy).unwrap(),
        before,
        "a session report modified older history"
    );
    check(1, 0);
    let conn = rusqlite::Connection::open(&db).unwrap();
    for (id, decision, command) in [("t0", "allow", "git status"), ("t1", "defer", "cargo test")] {
        conn.execute(
            "INSERT INTO hook_decisions(timestamp, session_id, tool_use_id, raw_cmd, decision, rtk_version)
             VALUES (?1, 'example', ?2, ?3, ?4, 'fixture')",
            rusqlite::params![chrono::Utc::now().to_rfc3339(), id, command, decision],
        ).unwrap();
    }
    drop(conn);
    check(2, 0);
    fs::write(claude.join("settings.json"), r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"rtk hook claude"}]}]}}"#).unwrap();
    check(3, 1);
}
