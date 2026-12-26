//! A cmdlet always works, so it must not be rewritten to an rtk command whose
//! program is missing, which is the usual case on a stock Windows PATH.

use std::path::Path;

mod common;

fn rewrite(cmd: &str, path: &Path) -> String {
    let output = common::rtk_command()
        .args(["rewrite", cmd])
        .env("PATH", path)
        .output()
        .expect("run rtk rewrite");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Put a stand-in program called `name` in `dir`. It is looked up, never run.
fn write_program(dir: &Path, name: &str, windows_ext: &str) {
    let path = if cfg!(windows) {
        dir.join(format!("{name}.{windows_ext}"))
    } else {
        dir.join(name)
    };
    std::fs::write(&path, "").expect("write stand-in");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("make stand-in executable");
    }
}

#[test]
fn cmdlets_are_rewritten_only_when_the_program_exists() {
    let bin = common::tempdir();
    let cases = [
        ("Get-ChildItem src", "ls", "rtk ls"),
        ("Get-ChildItem src -Recurse", "tree", "rtk tree"),
        ("Select-String foo src", "grep", "rtk grep"),
    ];
    for (cmd, _, _) in cases {
        assert_eq!(rewrite(cmd, bin.path()), "", "{cmd}");
    }
    assert_eq!(
        rewrite("Get-Content notes.txt", bin.path()),
        "rtk read notes.txt"
    );

    for (cmd, program, rtk_cmd) in cases {
        write_program(bin.path(), program, "exe");
        let rewritten = rewrite(cmd, bin.path());
        assert!(rewritten.starts_with(rtk_cmd), "{cmd} -> {rewritten}");
    }
}

#[cfg(windows)]
#[test]
fn windows_tree_com_does_not_count_as_tree() {
    let bin = common::tempdir();
    write_program(bin.path(), "tree", "com");
    assert_eq!(rewrite("Get-ChildItem src -Recurse", bin.path()), "");
}
