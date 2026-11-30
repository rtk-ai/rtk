//! `rtk init --show` reports imports from global CLAUDE.md, including imports
//! inside prose.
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
    let status = show(temp.path(), "\u{FEFF}  @RTK.md\r\n");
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

#[test]
fn show_ignores_mentions_that_claude_does_not_import() {
    let temp = common::tempdir();
    for example in [
        "Read @RTK.md.",
        "See @RTK.md, then go.",
        "See (@RTK.md) here.",
        "foo@RTK.md",
        "See `@RTK.md` here.",
        "See ``cat @RTK.md here``.",
        "```markdown\n@RTK.md\n```",
        "~~~~markdown\n~~~\n@RTK.md\n~~~~",
    ] {
        let status = show(temp.path(), example);
        assert!(
            status.contains("[--] Global (~/.claude/CLAUDE.md): exists but rtk not configured"),
            "inert reference {example:?} was reported as an import: {status}"
        );
    }
}
