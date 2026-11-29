//! `rtk init --show` reports the global CLAUDE.md as configured whenever it
//! contains @RTK.md, which includes one inside a sentence: Claude Code imports
//! that too.
use std::fs;
use std::path::Path;

mod common;

fn show(temp: &Path, claude_md: &str) -> String {
    let claude = temp.join("claude");
    fs::create_dir_all(&claude).expect("create claude dir");
    fs::write(claude.join("CLAUDE.md"), claude_md).expect("write CLAUDE.md");
    let output = common::rtk_command()
        .args(["init", "--show"])
        .env("CLAUDE_CONFIG_DIR", &claude)
        .env("HOME", temp)
        .current_dir(temp)
        .output()
        .expect("run rtk init --show");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf-8 stdout")
}

#[test]
fn show_reports_an_import_inside_a_sentence() {
    let temp = common::tempdir();
    let status = show(temp.path(), "Read @RTK.md for details.\n");
    assert!(
        status.contains("[ok] Global (~/.claude/CLAUDE.md): @RTK.md reference"),
        "Claude Code imports this reference: {status}"
    );
}

#[test]
fn show_reports_a_reference_on_its_own_line() {
    let temp = common::tempdir();
    let status = show(temp.path(), "Notes\n\n@RTK.md\n");
    assert!(
        status.contains("[ok] Global (~/.claude/CLAUDE.md): @RTK.md reference"),
        "a whole-line reference must still be reported: {status}"
    );
}

#[test]
fn show_reports_a_file_without_reference_as_not_configured() {
    let temp = common::tempdir();
    let status = show(temp.path(), "Notes\n");
    assert!(
        status.contains("[--] Global (~/.claude/CLAUDE.md): exists but rtk not configured"),
        "{status}"
    );
}
