mod common;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Output;

fn invoke(root: &Path, args: &[&str]) -> Output {
    common::rtk_command()
        .args(args)
        .current_dir(root)
        .env("CLAUDE_CONFIG_DIR", root)
        .env("RTK_DB_PATH", root.join("tracking.db"))
        .output()
        .unwrap()
}

fn report(root: &Path, args: &[&str]) -> Value {
    let out = invoke(root, args);
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn transcript(root: &Path, calls: &[(&str, &str, Value)]) {
    let project = root.join("projects/-elsewhere");
    fs::create_dir_all(&project).unwrap();
    let mut file = fs::File::create(project.join("s.jsonl")).unwrap();
    for (id, cmd, output) in calls {
        let call = json!({"type":"tool_use", "id":id, "name":"Bash","input":{"command":cmd}});
        writeln!(
            file,
            "{}",
            json!({"type":"assistant","message":{"content":[call]}})
        )
        .unwrap();
        if !output.is_null() {
            let result = json!({"type":"tool_result","tool_use_id":id,"content":output});
            writeln!(
                file,
                "{}",
                json!({"type":"user","message":{"content":[result]}})
            )
            .unwrap();
        }
    }
}

#[test]
fn ranks_by_observed_bytes_once_per_call_and_keeps_missing_results_distinct() {
    let dir = common::tempdir();
    let root = dir.path();
    transcript(
        root,
        &[
            ("1", "tinytool --first", json!("ab")),
            ("2", "tinytool positional", json!("x")),
            ("3", "pdfextract private-filename", json!("a".repeat(65536))),
            (
                "4",
                "pdfextract -",
                json!([{"type":"text","text":"é"},{"type":"text","text":"文"}]),
            ),
            ("5", "pdfextract --empty", Value::Null),
            ("6", "unknownsize", Value::Null),
            ("7", "emptyresult", json!("")),
            ("8", "tinytool && pdfextract", json!("x".repeat(90000))),
            ("9", "tinytool | pdfextract", json!("x".repeat(91000))),
            ("10", "RTK_DISABLED=1 git diff", json!("disabled")),
            ("11", "rtk git status", json!("done")),
            ("12", "rtk bypass git status", json!("bypassed")),
            ("13", "git diff -- private-filename", json!("test")),
            ("14", "nontext", json!([{"type":"image"}])),
        ],
    );
    let data = report(root, &["discover", "--misses", "--all", "-f", "json"]);
    assert_eq!(data["source"], "claude-code");
    assert_eq!(data["sessions_scanned"], 1);
    assert_eq!(data["calls"], 14);
    assert_eq!(data["matched_decisions"], 0);
    assert_eq!(data["compound_calls"], 2);
    assert_eq!(data["deferred"], json!([]));
    assert_eq!(data["unknown"].as_array().unwrap().len(), 1);
    assert_eq!(data["unknown"][0]["calls"], 1);
    assert!(!data.to_string().contains("private-filename"));
    assert_eq!(
        data["unsupported"],
        json!([
            {"command":"pdfextract","calls":3,"output_bytes":65541,"missing":1},
            {"command":"tinytool","calls":2,"output_bytes":3,"missing":0},
            {"command":"emptyresult","calls":1,"output_bytes":0,"missing":0},
            {"command":"nontext","calls":1,"output_bytes":null,"missing":1},
            {"command":"unknownsize","calls":1,"output_bytes":null,"missing":1}
        ])
    );
    let short = report(root, &["gain", "--misses", "--top", "1", "-f", "json"]);
    assert_eq!(short["unsupported"], json!([data["unsupported"][0]]));
    assert_eq!(short["unknown"], data["unknown"]);
    let text = invoke(root, &["discover", "--all", "--misses", "--limit", "1"]);
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(
        text.contains("Claude Code") && text.contains("pdfextract") && text.contains("65541"),
        "{text}"
    );
    assert!(!text.contains("tinytool") && !text.contains("private-filename"));
}

#[test]
fn only_matched_defer_is_confirmation_and_deny_is_not_a_miss() {
    let dir = common::tempdir();
    let root = dir.path();
    transcript(
        root,
        &[
            ("d", "git diff", json!("diff")),
            ("u", "git status", json!("status")),
            ("p", "git status", json!("allowed")),
            ("q", "git diff", json!("asked")),
            ("n", "git diff", json!("denied")),
            ("e", "nodriver --private", json!("rare")),
            ("r", "retiredfilter", json!("already covered")),
        ],
    );
    let old = report(root, &["discover", "--all", "-f", "json"]);
    assert!(old["supported"].is_array() && old["unsupported"].is_array());
    assert!(old.get("deferred").is_none());
    let conn = Connection::open(root.join("tracking.db")).unwrap();
    for (id, outcome) in [
        ("d", "defer"),
        ("p", "allow"),
        ("q", "ask"),
        ("n", "deny"),
        ("e", "defer"),
        ("r", "allow"),
    ] {
        conn.execute(
            "INSERT INTO hook_decisions(timestamp,session_id,tool_use_id,raw_cmd,decision,rtk_version)
             VALUES (?1, 's', ?2, 'command', ?3, 'test')",
             params![chrono::Utc::now().to_rfc3339(),id,outcome]
        ).unwrap();
    }
    let observed = report(root, &["gain", "--misses", "-f", "json"]);
    assert_eq!(observed["matched_decisions"], 6);
    assert_eq!(
        observed["deferred"],
        json!([{"command":"git","calls":1,"output_bytes":4,"missing":0}])
    );
    assert_eq!(
        observed["unknown"],
        json!([{"command":"git","calls":1,"output_bytes":6,"missing":0}])
    );
    assert_eq!(
        observed["unsupported"],
        json!([{"command":"nodriver","calls":1,"output_bytes":4,"missing":0}])
    );
    assert_eq!(
        report(root, &["discover", "--misses", "-f", "json"])["sessions_scanned"],
        0
    );
    assert_eq!(
        report(root, &["gain", "--misses", "--project", "-f", "json"])["sessions_scanned"],
        0
    );
    assert_eq!(
        report(
            root,
            &["discover", "--misses", "-p", "elsewhere", "-f", "json"]
        ),
        observed
    );
}

#[test]
fn rejects_unrelated_gain_flags_and_unsupported_formats() {
    let dir = common::tempdir();
    for args in [
        vec!["gain", "--misses", "--reset", "--yes"],
        vec!["gain", "--misses", "--history"],
        vec!["gain", "--top", "2"],
        vec!["gain", "--misses", "-f", "csv"],
        vec!["discover", "--misses", "-f", "csv"],
    ] {
        assert!(!invoke(dir.path(), &args).status.success(), "{args:?}");
    }
}

#[test]
fn text_distinguishes_no_sessions_no_misses_and_one_active_section() {
    let dir = common::tempdir();
    let text = || {
        let out = invoke(dir.path(), &["discover", "--all", "--misses"]);
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    assert!(text().contains("No Claude Code sessions"));
    transcript(dir.path(), &[("rtk", "rtk git status", json!("a"))]);
    assert!(text().contains("No matching commands"));
    for (cmd, heading) in [
        ("noveltool 'a|b'", "currently supported filter"),
        ("git diff", "historical hook evidence"),
    ] {
        transcript(dir.path(), &[("unseen", cmd, json!("a"))]);
        let report = text();
        assert!(report.contains(heading), "{report}");
        assert!(!report.contains("No matching commands"));
    }
}

#[test]
fn equal_byte_totals_break_ties_by_frequency_then_name() {
    let dir = common::tempdir();
    transcript(
        dir.path(),
        &[
            ("1", "zuluunknown", json!("ab")),
            ("2", "zuluunknown -h", json!("c")),
            ("3", "xyzunknown", json!("abc")),
            ("4", "abcunknown", json!("abc")),
            ("5", "xyzunknown\nabcunknown", json!("abc".repeat(100))),
        ],
    );
    let value = report(dir.path(), &["gain", "--misses", "-f", "json"]);
    let names: Vec<_> = value["unsupported"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["command"])
        .collect();
    assert_eq!(names, ["zuluunknown", "abcunknown", "xyzunknown"]);
    assert_eq!(value["compound_calls"], 1);
}

#[test]
fn groups_by_invoked_program_even_when_rules_share_a_target() {
    let dir = common::tempdir();
    transcript(
        dir.path(),
        &[
            ("a", "tail -n 20 private-file", json!("abc")),
            ("b", "X=1 /usr/bin/tail -n 20 private-file", json!("abc")),
            ("c", "cat private-file", json!("abc")),
            ("d", "RTK_DISABLED=1 tail -n 20 private-file", json!("abc")),
        ],
    );
    let data = report(dir.path(), &["gain", "--misses", "-f", "json"]);
    assert_eq!(
        data["unknown"],
        json!([
            {"command":"tail","calls":2,"output_bytes":6,"missing":0},
            {"command":"cat","calls":1,"output_bytes":3,"missing":0}
        ])
    );
}
