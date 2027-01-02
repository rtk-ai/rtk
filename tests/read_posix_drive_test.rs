#![cfg(windows)]
//! `rtk read /d/x` (as rewritten from `cat /d/x`) must open the file on native Windows, and the
//! `hook.before_tool.read` rules must see the resolved `D:/x` path, evaluated once.
mod common;

use std::path::Path;
use std::process::Output;

/// Returns (posix spelling `/c/...`, native spelling `C:/...`) of `file`.
fn spellings(file: &Path) -> (String, String) {
    let native = file.to_str().expect("utf8 path").replace('\\', "/");
    let (drive, rest) = native.split_once(':').expect("drive prefix");
    (format!("/{}{}", drive.to_ascii_lowercase(), rest), native)
}

fn read(posix: &str, rule_prefix: Option<&str>) -> Output {
    let config = common::tempdir();
    if let Some(prefix) = rule_prefix {
        std::fs::write(
            config.path().join("pipeline.toml"),
            format!(
                "schema_version = 1\n[pipeline]\nname = \"posix-drive\"\n\n\
                 [[hook.before_tool.read]]\nname = \"deny-prefix\"\n\
                 when = {{ file_path_starts_with = \"{prefix}\" }}\n\
                 action = \"deny\"\nmessage = \"blocked-by-test-rule\"\n"
            ),
        )
        .expect("write pipeline.toml");
    }
    let mut cmd = common::rtk_command();
    cmd.env("RTK_CONFIG_DIR", config.path());
    cmd.args(["read", posix]).output().expect("run rtk read")
}

fn fixture() -> (tempfile::TempDir, String, String) {
    let dir = common::tempdir();
    let file = dir.path().join("a.txt");
    std::fs::write(&file, "hello\n").expect("write fixture");
    let (posix, native) = spellings(&file);
    assert!(!Path::new(&posix).exists(), "{posix} must need resolution");
    (dir, posix, native)
}

#[test]
fn reads_posix_drive_path_without_rules() {
    let (_dir, posix, _) = fixture();
    let out = read(&posix, None);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hello\n");
}

// The OSS build has no pipeline engine (`before_read_decision` always returns `None`), so the
// hook scenarios only make sense with the `engine` feature.
#[cfg(feature = "engine")]
#[test]
fn hook_rule_written_with_posix_spelling_does_not_match() {
    let (_dir, posix, _) = fixture();
    let prefix = &posix[..3]; // "/c/"
    let out = read(&posix, Some(prefix));
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hello\n");
}

#[cfg(feature = "engine")]
#[test]
fn hook_rule_written_with_native_spelling_blocks() {
    let (_dir, posix, native) = fixture();
    // The resolved path always carries an upper-case drive letter ("C:/").
    let prefix = native[..3].to_ascii_uppercase();
    let out = read(&posix, Some(&prefix));
    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "blocked-by-test-rule"
    );
}
