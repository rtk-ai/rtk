//! Where `rtk docker compose` finds its compose command.
//!
//! The rewrite of a standalone `docker-compose` command lands in `rtk docker compose`, so the
//! host may have only the standalone binary. These tests put recording stubs on `PATH` and
//! check which one the real binary runs, and what `ps` shows when the binary cannot produce
//! the `--format` listing RTK prefers.

#![cfg(unix)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn stub(path: &Path, body: &str) {
    fs::write(path, body).expect("write stub");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod stub");
}

fn path_with(bin: &Path) -> String {
    format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

/// A compose v2 stub: records its arguments and answers `ps` in both raw and `--format` form.
fn compose_v2_stub(log: &Path) -> String {
    format!(
        "#!/bin/sh\n\
         printf '%s\\n' \"$*\" >> '{}'\n\
         case \"$*\" in\n\
         \x20 *--format*) printf 'web-1\\tnginx\\tUp 1 hour\\t0.0.0.0:80->80/tcp\\n' ;;\n\
         \x20 *) printf 'NAME IMAGE STATUS PORTS\\nweb-1 nginx Up 1 hour 0.0.0.0:80->80/tcp\\n' ;;\n\
         esac\n",
        log.display()
    )
}

/// A v1 `docker-compose` stub. Its `ps` only knows `-q`, `--services`, `--filter` and `-a`
/// (compose 1.29), so it rejects `--format` the way click does.
fn compose_v1_stub(log: &Path) -> String {
    format!(
        "#!/bin/sh\n\
         printf '%s\\n' \"$*\" >> '{}'\n\
         case \"$*\" in\n\
         \x20 *--format*) echo 'No such option: --format' >&2; exit 2 ;;\n\
         \x20 *) printf '     Name     Command   State   Ports\\nweb-1   nginx     Up      0.0.0.0:80->80/tcp\\n' ;;\n\
         esac\n",
        log.display()
    )
}

/// A `docker` stub whose compose plugin probe fails, like a docker without the plugin.
fn stub_docker_without_plugin(bin: &Path) {
    stub(
        &bin.join("docker"),
        "#!/bin/sh\necho \"docker: 'compose' is not a docker command\" >&2\nexit 1\n",
    );
}

/// A v1 `docker-compose` stub whose `build` speaks the legacy builder's words: no
/// `[+] Building ... FINISHED` summary, only `Building <service>`, steps and
/// `Successfully built/tagged`.
fn compose_v1_build_stub(log: &Path) -> String {
    format!(
        "#!/bin/sh\n\
         printf '%s\\n' \"$*\" >> '{}'\n\
         printf 'Building web\\nStep 1/2 : FROM nginx:1.25\\n ---> abc123\\nStep 2/2 : RUN true\\n ---> def456\\nSuccessfully built def456\\nSuccessfully tagged app_web:latest\\n'\n",
        log.display()
    )
}

#[test]
fn compose_ps_falls_back_to_the_standalone_v1_binary() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = dir.path().join("bin");
    fs::create_dir_all(&bin).expect("create stub dir");
    let log = dir.path().join("compose.log");

    stub_docker_without_plugin(&bin);
    stub(&bin.join("docker-compose"), &compose_v1_stub(&log));

    let out = common::rtk_command()
        .args(["docker", "compose", "ps"])
        .env("PATH", path_with(&bin))
        .output()
        .expect("run rtk");

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The raw `ps` listing still reaches the caller, and the failed listing filter stays
    // quiet: the command the user typed succeeded.
    assert!(
        stdout.contains("Name") && stdout.contains("web-1"),
        "stdout: {stdout}"
    );
    assert!(
        !stdout.contains("[compose]"),
        "v1 has no `--format` to build the compact listing: {stdout}"
    );
    assert!(
        !stderr.contains("No such option"),
        "the optional `--format` attempt must not surface as an error: {stderr}"
    );

    let calls = fs::read_to_string(&log).expect("read calls");
    assert!(
        calls.lines().all(|line| line.starts_with("ps")),
        "the standalone binary must run the subcommand without `compose`: {calls:?}"
    );
    assert!(
        calls.lines().any(|line| line.contains("--format")),
        "the compact attempt should still be made: {calls:?}"
    );
}

#[test]
fn compose_build_keeps_the_v1_legacy_outcome() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = dir.path().join("bin");
    fs::create_dir_all(&bin).expect("create stub dir");
    let log = dir.path().join("compose.log");

    stub_docker_without_plugin(&bin);
    stub(&bin.join("docker-compose"), &compose_v1_build_stub(&log));

    let out = common::rtk_command()
        .args(["docker", "compose", "build", "web"])
        .env("PATH", path_with(&bin))
        .output()
        .expect("run rtk");

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Building web"), "stdout: {stdout}");
    assert!(
        stdout.contains("Successfully tagged app_web:latest"),
        "the v1 outcome must survive the filter: {stdout}"
    );
    let calls = fs::read_to_string(&log).expect("read calls");
    assert!(
        calls.lines().all(|line| line.starts_with("build ")),
        "the standalone binary must run the subcommand without `compose`: {calls:?}"
    );
}

#[test]
fn compose_ps_uses_the_standalone_v2_listing_when_it_supports_format() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = dir.path().join("bin");
    fs::create_dir_all(&bin).expect("create stub dir");
    let log = dir.path().join("compose.log");

    stub_docker_without_plugin(&bin);
    stub(&bin.join("docker-compose"), &compose_v2_stub(&log));

    let out = common::rtk_command()
        .args(["docker", "compose", "ps"])
        .env("PATH", path_with(&bin))
        .output()
        .expect("run rtk");

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("[compose] 1 services") && stdout.contains("web-1"),
        "stdout: {stdout}"
    );
    let calls = fs::read_to_string(&log).expect("read calls");
    assert!(
        calls.lines().all(|line| line.starts_with("ps")),
        "the standalone binary must run the subcommand without `compose`: {calls:?}"
    );
}

#[test]
fn compose_uses_the_plugin_when_it_is_available() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bin = dir.path().join("bin");
    fs::create_dir_all(&bin).expect("create stub dir");
    let log = dir.path().join("compose.log");

    stub(
        &bin.join("docker"),
        &format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> '{}'\n\
             if [ \"$*\" = 'compose version' ]; then exit 0; fi\n\
             case \"$*\" in\n\
             \x20 *--format*) printf 'web-1\\tnginx\\tUp 1 hour\\t0.0.0.0:80->80/tcp\\n' ;;\n\
             \x20 *) printf 'NAME IMAGE STATUS PORTS\\nweb-1 nginx Up 1 hour 0.0.0.0:80->80/tcp\\n' ;;\n\
             esac\n",
            log.display()
        ),
    );
    // If the fallback ran, it would fail the command.
    stub(&bin.join("docker-compose"), "#!/bin/sh\nexit 1\n");

    let out = common::rtk_command()
        .args(["docker", "compose", "ps"])
        .env("PATH", path_with(&bin))
        .output()
        .expect("run rtk");

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("[compose] 1 services") && stdout.contains("web-1"),
        "stdout: {stdout}"
    );
    let calls = fs::read_to_string(&log).expect("read calls");
    assert!(
        calls.lines().all(|line| line.starts_with("compose ")),
        "the plugin must receive the `compose` word: {calls:?}"
    );
}
