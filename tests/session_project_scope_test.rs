//! The default session scope is the current project. An explicit filter can cover siblings.
use std::fs;

mod common;

#[test]
fn discover_and_learn_distinguish_current_project_from_a_search() {
    let root = common::tempdir();
    let cwd = root.path().join("scope-alpha");
    let claude = root.path().join("claude");
    fs::create_dir(&cwd).unwrap();
    #[cfg(unix)]
    let cwd = cwd.canonicalize().unwrap();
    let slug: String = cwd
        .to_string_lossy()
        .chars()
        .map(|c| {
            if !c.is_ascii() || "/. _[]:\\".contains(c) {
                '-'
            } else {
                c
            }
        })
        .collect();
    for name in [
        slug.clone(),
        format!("{slug}-prod"),
        "unrelated".to_string(),
    ] {
        let folder = claude.join("projects").join(name);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("session.jsonl"), "{}\n").unwrap();
    }

    let run = |args: &[&str], selection: &[&str]| {
        let out = common::rtk_command()
            .args(args)
            .args(selection)
            .current_dir(&cwd)
            .env("CLAUDE_CONFIG_DIR", &claude)
            .output()
            .expect("run rtk");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    for (selection, count) in [
        (&[][..], 1),
        (&["-p", "scope-alpha"][..], 2),
        (&["--all"][..], 3),
    ] {
        let json: serde_json::Value =
            serde_json::from_str(&run(&["discover", "-f", "json"], selection)).unwrap();
        assert_eq!(json["sessions_scanned"], count, "discover {selection:?}");
        let learned = run(&["learn"], selection);
        assert!(
            learned.contains(&format!("in {count} session")),
            "learn {selection:?}: {learned}"
        );
    }
}
