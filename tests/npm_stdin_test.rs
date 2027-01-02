//! npm scripts and npx tools must receive what the caller pipes in: a tool that
//! reads an empty stdin still exits 0, so losing the data is silent.

use std::io::Write;
use std::path::Path;
use std::process::Stdio;

mod common;

/// Put a stand-in for `name` in `dir` that copies its stdin to its stdout.
fn write_stdin_echo(dir: &Path, name: &str) {
    #[cfg(windows)]
    std::fs::write(
        dir.join(format!("{name}.cmd")),
        "@\"%SystemRoot%\\System32\\findstr.exe\" \"^\"\r\n",
    )
    .expect("write stand-in");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\nexec cat\n").expect("write stand-in");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("make stand-in executable");
    }
}

#[test]
fn npm_and_npx_forward_piped_stdin() {
    for args in [["npm", "read-stdin"], ["npx", "some-tool"]] {
        let bin = common::tempdir();
        write_stdin_echo(bin.path(), args[0]);
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(bin.path().to_path_buf()).chain(std::env::split_paths(&inherited)),
        )
        .expect("join PATH");

        let mut child = common::rtk_command()
            .args(args)
            .env("PATH", path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rtk");
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(b"moo from stdin\n")
            .expect("write stdin");
        let out = child.wait_with_output().expect("wait for rtk");

        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("moo from stdin"),
            "rtk {} must forward piped stdin, got stdout {stdout:?}, stderr {:?}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
