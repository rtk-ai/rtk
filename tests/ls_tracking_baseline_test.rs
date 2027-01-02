#![cfg(unix)]
//! Verifies `rtk ls` tracks token savings against native `ls` output instead of internal `ls -l` (#561).

use rusqlite::Connection;
use std::fs::{self, File};
use std::path::Path;
use std::process::Output;

mod common;

type Row = (i64, i64, i64, f64); // (input_tokens, output_tokens, saved_tokens, savings_pct)

fn tokens(bytes: &[u8]) -> i64 {
    bytes.len().div_ceil(4) as i64
}

fn native_ls(dir: &Path, args: &[&str]) -> Output {
    common::native_command("ls")
        .env("LC_ALL", "C")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run native ls")
}

fn rtk_ls(dir: &Path, args: &[&str]) -> (Output, Row) {
    let db_dir = common::tempdir();
    let db = db_dir.path().join("rtk.db");
    let out = common::rtk_command()
        .env("LC_ALL", "C")
        .env("RTK_DB_PATH", &db)
        .arg("ls")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run rtk ls");

    let conn = Connection::open(&db).expect("open tracking db");
    let sql = "SELECT COUNT(*), MAX(input_tokens), MAX(output_tokens), MAX(saved_tokens), MAX(savings_pct) FROM commands";
    let (count, input, output, saved, pct): (i64, i64, i64, i64, f64) = conn
        .query_row(sql, [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .expect("read tracked row");
    assert_eq!(count, 1, "expected 1 tracked row for rtk ls {args:?}");
    (out, (input, output, saved, pct))
}

fn file(dir: &Path, name: &str, len: u64) {
    File::create(dir.join(name))
        .and_then(|f| f.set_len(len))
        .expect("create file");
}

fn assert_zero_savings((input, output, saved, pct): Row, expected: i64) {
    assert_eq!((input, output, saved), (expected, expected, 0));
    assert!((pct - 0.0).abs() < f64::EPSILON);
}

fn assert_positive_savings((input, output, saved, pct): Row, exp_in: i64, exp_out: i64) {
    assert_eq!((input, output, saved), (exp_in, exp_out, exp_in - exp_out));
    assert!(saved > 0);
    assert!((pct - (saved as f64 / input as f64) * 100.0).abs() < 1e-6);
}

#[test]
fn bare_ls_tracks_native_ls_baseline_not_ls_l() {
    let dir = common::tempdir();
    for name in ["alpha", "beta", "gamma", "docs"] {
        fs::create_dir(dir.path().join(name)).expect("create dir");
    }
    for (name, len) in [("Cargo.toml", 512), ("README.md", 2048), ("main.rs", 128)] {
        file(dir.path(), name, len);
    }

    let native = native_ls(dir.path(), &[]);
    let native_l = native_ls(dir.path(), &["-l"]);
    let (rtk, row) = rtk_ls(dir.path(), &[]);
    assert!(rtk.status.success() && rtk.stdout == native.stdout);
    assert!(tokens(&native_l.stdout) > tokens(&native.stdout) * 3);
    assert_zero_savings(row, tokens(&native.stdout));

    let empty = common::tempdir();
    let (rtk_empty, empty_row) = rtk_ls(empty.path(), &[]);
    assert!(rtk_empty.status.success() && rtk_empty.stdout.is_empty());
    assert_zero_savings(empty_row, 0);
}

#[test]
fn recursive_ls_tracks_true_savings_against_native_ls_r() {
    let dir = common::tempdir();
    for sub in ["alpha", "beta", "gamma", "delta"] {
        let p = dir.path().join(sub);
        fs::create_dir(&p).expect("create subdir");
        for i in 0..20 {
            file(&p, &format!("module_with_a_long_name_{i:02}.rs"), 256);
        }
    }

    let native_r = native_ls(dir.path(), &["-R"]);
    let native_lr = native_ls(dir.path(), &["-l", "-R"]);
    let (rtk, row) = rtk_ls(dir.path(), &["-R"]);
    assert!(rtk.status.success() && tokens(&rtk.stdout) < tokens(&native_r.stdout));
    assert!(tokens(&native_r.stdout) * 2 < tokens(&native_lr.stdout));
    assert_positive_savings(row, tokens(&native_r.stdout), tokens(&rtk.stdout));
}

#[test]
fn long_ls_la_preserves_accurate_savings() {
    // List a private child dir so `..` is not the shared scratch root (whose nlink shifts across parallel tests).
    let dir = common::tempdir();
    let target = dir.path().join("target");
    fs::create_dir_all(target.join("src")).expect("create dir");
    for (name, len) in [(".env", 32), ("Cargo.toml", 512), ("README.md", 2048)] {
        file(&target, name, len);
    }

    let native = native_ls(&target, &["-la"]);
    let (rtk, row) = rtk_ls(&target, &["-la"]);
    assert!(rtk.status.success() && tokens(&rtk.stdout) < tokens(&native.stdout));
    assert_positive_savings(row, tokens(&native.stdout), tokens(&rtk.stdout));
}

#[test]
fn nonexistent_and_partial_errors_preserve_exit_stderr_and_baseline() {
    let dir = common::tempdir();
    let native = native_ls(dir.path(), &["does_not_exist"]);
    let (rtk, row) = rtk_ls(dir.path(), &["does_not_exist"]);
    assert!(!native.status.success() && rtk.status.code() == native.status.code());
    assert!(rtk.stdout.is_empty() && !rtk.stderr.is_empty());
    assert_zero_savings(row, tokens(&rtk.stderr));

    let existing = dir.path().join("existing_dir");
    fs::create_dir(&existing).expect("create dir");
    for name in ["alpha.txt", "beta.txt", "gamma.txt", "delta.txt"] {
        file(&existing, name, 64);
    }
    let args = ["existing_dir", "missing_entry"];
    let native_p = native_ls(dir.path(), &args);
    let (rtk_p, row_p) = rtk_ls(dir.path(), &args);
    assert!(!native_p.status.success() && rtk_p.status.code() == native_p.status.code());
    assert_eq!(rtk_p.stdout, native_p.stdout);
    assert!(!rtk_p.stdout.is_empty() && !rtk_p.stderr.is_empty());
    assert_zero_savings(
        row_p,
        tokens(&[&native_p.stdout[..], &rtk_p.stderr[..]].concat()),
    );
}
