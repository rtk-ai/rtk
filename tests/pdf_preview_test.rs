#![cfg(unix)]
mod common;
use std::{fs, os::unix::fs::PermissionsExt};

#[test]
fn pdftotext_explicit_preview_only_and_native_failure() {
    let d = common::tempdir();
    let tool = d.path().join("pdftotext");
    fs::write(
        &tool,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >&2\n/bin/cat data\nexit 7\n",
    )
    .unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    let data = format!("page 1\x0c{}END", "中".repeat(10000));
    let run = |args: &[&str]| {
        common::rtk_command()
            .current_dir(d.path())
            .env("PATH", d.path())
            .arg("pdftotext")
            .args(args)
            .output()
            .unwrap()
    };
    fs::write(d.path().join("data"), vec![65; 8193]).unwrap();
    assert!(run(&["--preview", "file.pdf", "-"]).stdout.len() > 8193);
    fs::write(d.path().join("data"), &data).unwrap();
    let preview = run(&["--preview", "-f", "2", "a file.pdf", "-"]);
    assert_eq!(preview.status.code(), Some(7));
    assert_eq!(preview.stderr, b"-f\n2\na file.pdf\n-\n");
    let text = String::from_utf8(preview.stdout).unwrap();
    assert!(text.starts_with("page 1\x0c中"));
    assert!(text.len() < 8500 && text.contains("-f") && !text.contains("END"));
    for args in [
        &["file.pdf", "-"][..],
        &["--preview", "file.pdf", "file.txt"],
    ] {
        assert_eq!(run(args).stdout, data.as_bytes());
    }
}
