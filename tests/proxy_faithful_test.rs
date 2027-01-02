//! EKS queries and the proxy escape hatch must preserve the AWS CLI result (#3549).

mod common;

#[cfg(unix)]
#[test]
fn eks_query_preserves_output_format_and_errors() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let bin = common::tempdir();
    let aws = bin.path().join("aws");
    fs::write(
        &aws,
        r#"#!/bin/sh
printf 'arg=<%s>\n' "$@" >&2
case " $* " in
    *' --name missing '*) echo ResourceNotFoundException >&2; exit 254 ;;
    *' --output text '*) printf 'ACTIVE\n' ;;
    *) printf '["demo"]\n' ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&aws, fs::Permissions::from_mode(0o755)).unwrap();

    for args in [
        &[
            "describe-cluster",
            "--name",
            "demo",
            "--query",
            "cluster.status",
            "--output",
            "text",
        ][..],
        &[
            "describe-cluster",
            "--name",
            "missing",
            "--query=cluster.status",
        ],
        &[
            "--region",
            "us-west-2",
            "list-clusters",
            "--query=sort(clusters) | [0]",
            "--output=json",
        ],
    ] {
        let run = |cmd: &mut std::process::Command| {
            cmd.arg("eks")
                .args(args)
                .env("PATH", bin.path())
                .output()
                .unwrap()
        };
        let native = run(&mut common::native_command("aws"));
        let wrapped = run(common::rtk_command().arg("aws"));
        assert_eq!(wrapped.status.code(), native.status.code(), "{args:?}");
        assert_eq!(wrapped.stdout, native.stdout, "{args:?}");
        assert_eq!(wrapped.stderr, native.stderr, "{args:?}");
    }
}

#[cfg(unix)]
#[test]
fn proxy_preserves_args_streams_and_exit_code() {
    let output = common::rtk_command()
        .args([
            "proxy",
            "sh",
            "-c",
            "printf 'out:%s' \"$1\"; printf 'err:%s' \"$2\" >&2; exit 23",
            "proxy-fixture",
            "value with spaces",
            "--query=cluster.status",
        ])
        .output()
        .expect("run rtk proxy fixture");

    assert_eq!(
        output.status.code(),
        Some(23),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "out:value with spaces"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "err:--query=cluster.status"
    );
}

#[cfg(windows)]
#[test]
fn proxy_preserves_args_streams_and_exit_code() {
    let fixture_dir = common::tempdir();
    let script = fixture_dir.path().join("proxy-fixture.ps1");
    std::fs::write(
        &script,
        "[Console]::Out.Write('out:' + $args[0]); [Console]::Error.Write('err:' + $args[1]); exit 23",
    )
    .expect("write proxy fixture");

    let output = common::rtk_command()
        .arg("proxy")
        .arg("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&script)
        .args(["value with spaces", "--query=cluster.status"])
        .output()
        .expect("run rtk proxy fixture");

    assert_eq!(
        output.status.code(),
        Some(23),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "out:value with spaces"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "err:--query=cluster.status"
    );
}
