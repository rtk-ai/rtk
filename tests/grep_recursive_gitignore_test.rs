#![cfg(unix)]
//! End-to-end tests for recursive `rtk grep` honoring `.gitignore`, `.ignore`,
//! `.git/info/exclude`, global gitignore, `[filters].ignore_dirs`, `--exclude-dir`,
//! chunked execution, walk error propagation, and hook-safe `rtk bypass grep` disclosure.

use rusqlite::Connection;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

mod common;

fn rtk() -> Command {
    let mut cmd = common::rtk_command();
    cmd.env("LC_ALL", "C");
    cmd
}

fn p(dir: &TempDir) -> &str {
    dir.path().to_str().unwrap()
}

fn sub(dir: &TempDir, rel: &str) -> String {
    dir.path().join(rel).to_string_lossy().into_owned()
}

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (rel, body) in files {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir parent");
        }
        fs::write(path, body).expect("write fixture");
    }
}

fn assert_out(out: &str, has: &[&str], lacks: &[&str]) {
    for h in has {
        assert!(out.contains(h), "missing {h:?} in:\n{out}");
    }
    for l in lacks {
        assert!(!out.contains(l), "unexpected {l:?} in:\n{out}");
    }
}

fn run_cmd(cmd: &mut Command) -> (i32, String, String) {
    let out = cmd.output().expect("spawn rtk");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn grep(args: &[&str]) -> (i32, String, String) {
    run_cmd(rtk().arg("grep").args(args))
}

fn grep_raw(args: &[&str]) -> Output {
    rtk().arg("grep").args(args).output().expect("spawn rtk")
}

fn run_stdin(dir: &Path, args: &[&str], input: &[u8]) -> (i32, String, String) {
    let mut child = rtk()
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rtk");
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().expect("wait rtk");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn rtk_with_grep_shim(bin_dir: &Path, script: &str) -> Command {
    fs::create_dir_all(bin_dir).unwrap();
    let shim = bin_dir.join("grep");
    fs::write(&shim, script).unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    let orig = std::env::var("PATH").unwrap_or_default();
    let real = which::which("grep").expect("host grep");
    let mut cmd = rtk();
    cmd.env("PATH", format!("{}:{orig}", bin_dir.display()))
        .env("RTK_TEST_REAL_GREP", real);
    cmd
}

#[test]
fn gitignore_honored_for_r_recursive_and_d_recurse_with_bypass_escape_hatch() {
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            (".git/HEAD", "ref\n"),
            (".gitignore", "ignored_dir/\n*.log\n"),
            ("keep.rs", "NEEDLE in keep\n"),
            ("debug.log", "NEEDLE in log\n"),
            ("ignored_dir/sub.rs", "NEEDLE in ignored\n"),
        ],
    );

    let sets: &[&[&str]] = &[
        &["-rn"],
        &["--recursive", "-n"],
        &["-d", "recurse", "-n"],
        &["-Rn"],
        #[cfg(target_os = "linux")]
        &["-d", "rec", "-n"],
    ];

    for flags in sets {
        let mut args = flags.to_vec();
        args.extend_from_slice(&["NEEDLE", p(&dir)]);
        let (code, out, _) = grep(&args);
        assert_eq!(code, 0, "args={args:?}");
        assert_out(
            &out,
            &[
                "keep.rs",
                "[rtk] skipped 2 ignored entries; run `rtk bypass grep ",
            ],
            &["debug.log", "ignored_dir"],
        );
    }

    let (code, b_out, _) = run_cmd(rtk().args(["bypass", "grep", "-rn", "NEEDLE", p(&dir)]));
    assert_eq!(code, 0);
    assert_out(&b_out, &["keep.rs", "debug.log", "ignored_dir"], &[]);
}

#[test]
fn git_info_exclude_and_global_gitignore_are_honored() {
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            (".git/info/exclude", "excluded_local/\n"),
            ("excluded_local/a.rs", "NEEDLE\n"),
            ("global_skip.tmp", "NEEDLE\n"),
            ("keep.rs", "NEEDLE\n"),
        ],
    );
    let xdg = tempfile::tempdir().unwrap();
    write_files(xdg.path(), &[("git/ignore", "*.tmp\n")]);

    let mut cmd = rtk();
    cmd.env("HOME", xdg.path())
        .env("XDG_CONFIG_HOME", xdg.path())
        .env_remove("GIT_CONFIG_GLOBAL")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .args(["grep", "-rn", "NEEDLE", p(&dir)]);
    let (code, out, _) = run_cmd(&mut cmd);
    assert_eq!(code, 0);
    assert_out(
        &out,
        &["keep.rs", "skipped 2 ignored entries"],
        &["excluded_local", "global_skip.tmp"],
    );
}

#[test]
fn vcs_dirs_pruned_without_counting_and_dotfiles_kept() {
    let dir = tempfile::tempdir().unwrap();
    let vcs_dirs = [".git", ".svn", ".hg", ".bzr", ".jj", ".sl"];
    for vcs in vcs_dirs {
        write_files(dir.path(), &[(&format!("{vcs}/meta"), "NEEDLE\n")]);
    }
    write_files(
        dir.path(),
        &[
            (".env", "NEEDLE=env\n"),
            (".github/workflows/ci.yml", "NEEDLE\n"),
            (".claude/settings.json", "NEEDLE\n"),
            (".claude/worktrees/wt1/dup.rs", "NEEDLE\n"),
        ],
    );

    let (code, out, _) = grep(&["-rn", "NEEDLE", p(&dir)]);
    assert_eq!(code, 0);
    assert_out(
        &out,
        &[
            ".env",
            ".github/workflows/ci.yml",
            ".claude/settings.json",
            "skipped 1 ignored entry;",
        ],
        &[
            "worktrees",
            ".git/",
            ".svn/",
            ".hg/",
            ".bzr/",
            ".jj/",
            ".sl/",
        ],
    );
}

#[test]
fn partial_filters_config_ignore_dirs_parses_and_prunes() {
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[("sandbox/x.rs", "NEEDLE\n"), ("src/main.rs", "NEEDLE\n")],
    );

    // Write config at both Linux (`XDG_CONFIG_HOME`) and macOS (`Library/Application Support`) paths.
    let home = tempfile::tempdir().unwrap();
    let cfg = "[filters]\nignore_dirs = [\"sandbox\"]\n";
    write_files(
        home.path(),
        &[
            (".config/rtk/config.toml", cfg),
            ("Library/Application Support/rtk/config.toml", cfg),
        ],
    );

    let mut cmd = rtk();
    cmd.env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .args(["grep", "-rn", "NEEDLE", p(&dir)]);
    let (code, out, _) = run_cmd(&mut cmd);
    assert_eq!(code, 0);
    assert_out(
        &out,
        &["src/main.rs", "skipped 1 ignored entry"],
        &["sandbox"],
    );
}

#[test]
fn exclude_dir_emulated_nested_and_root_without_counting_in_rtk_disclosure() {
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            ("gen_v1/a.rs", "NEEDLE\n"),
            ("src/b.rs", "NEEDLE\n"),
            ("node_modules/pkg/m.js", "NEEDLE\n"),
        ],
    );

    let (code, out, _) = grep(&["-rn", "--exclude-dir=gen_*", "NEEDLE", p(&dir)]);
    assert_eq!(code, 0);
    assert_out(&out, &["src/b.rs", "skipped 1 ignored entry"], &["gen_v1"]);

    // Depth-0 `--exclude-dir` matching root operand exits 1 silently (GNU grep parity).
    let (rc, ro, _) = grep(&[
        "-rn",
        "--exclude-dir=gen_v1",
        "NEEDLE",
        &sub(&dir, "gen_v1"),
    ]);
    assert_eq!((rc, ro.is_empty()), (1, true), "{ro}");

    // Depth-0 `[filters].ignore_dirs` keeps explicit-root override.
    let (nc, no, _) = grep(&["-rn", "NEEDLE", &sub(&dir, "node_modules")]);
    assert_eq!(nc, 0);
    assert_out(&no, &["m.js"], &[]);

    // Implicit CWD with `--exclude-dir=.*` skips `.hidden/` without excluding CWD `.`,
    // whereas explicit `.` matches `.*` and exits 1 (GNU grep parity).
    write_files(dir.path(), &[(".hidden/h.rs", "NEEDLE\n")]);
    let mut cwd_cmd = rtk();
    cwd_cmd
        .current_dir(dir.path())
        .args(["grep", "-rn", "--exclude-dir=.*", "NEEDLE"]);
    let (ic, io, _) = run_cmd(&mut cwd_cmd);
    assert_eq!(ic, 0, "{io}");
    assert_out(&io, &["src/b.rs"], &[".hidden"]);

    let mut dot_cmd = rtk();
    dot_cmd
        .current_dir(dir.path())
        .args(["grep", "-rn", "--exclude-dir=.*", "NEEDLE", "."]);
    let (dc, do_, _) = run_cmd(&mut dot_cmd);
    assert_eq!((dc, do_.is_empty()), (1, true), "{do_}");
}

#[test]
fn explicit_ignored_root_is_searched_while_non_ignored_subdir_inherits_parent() {
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            (".git/HEAD", "ref\n"),
            (".gitignore", "node_modules/\nbuild/**\n*.gen\n"),
            ("node_modules/pkg/index.js", "NEEDLE\n"),
            ("build/out/bundle.js", "NEEDLE\n"),
            ("src/app.rs", "NEEDLE\n"),
            ("src/app.gen", "NEEDLE\n"),
        ],
    );

    for (target, want) in [("node_modules/pkg", "index.js"), ("build", "bundle.js")] {
        let (code, out, _) = grep(&["-rn", "NEEDLE", &sub(&dir, target)]);
        assert_eq!(code, 0);
        assert_out(&out, &[want], &[]);
    }

    let (c3, s3, _) = grep(&["-rn", "NEEDLE", &sub(&dir, "src")]);
    assert_eq!(c3, 0);
    assert_out(&s3, &["app.rs", "skipped 1 ignored entry"], &["app.gen"]);
}

#[test]
fn omitted_path_strips_dot_slash_explicit_dot_keeps_it_and_dash_file_does_not_hijack_stdin() {
    let dir = tempfile::tempdir().unwrap();
    write_files(dir.path(), &[("keep.rs", "NEEDLE\n")]);

    let (c1, s1, _) = run_cmd(
        rtk()
            .current_dir(dir.path())
            .args(["grep", "-rn", "NEEDLE"]),
    );
    assert_eq!((c1, s1.as_str()), (0, "keep.rs:1:NEEDLE\n"));

    let (c2, s2, _) = run_cmd(
        rtk()
            .current_dir(dir.path())
            .args(["grep", "-rn", "NEEDLE", "."]),
    );
    assert_eq!((c2, s2.as_str()), (0, "./keep.rs:1:NEEDLE\n"));

    // CWD file literally named `-` must stay `./-` so grep reads the file, NOT piped stdin.
    let dash = tempfile::tempdir().unwrap();
    write_files(dash.path(), &[("-", "NEEDLE FILE\n")]);
    let (c3, s3, _) = run_stdin(dash.path(), &["grep", "-rn", "NEEDLE"], b"NEEDLE STDIN\n");
    assert_eq!(c3, 0);
    assert_out(
        &s3,
        &["./-:1:NEEDLE FILE"],
        &["NEEDLE STDIN", "standard input"],
    );
}

#[test]
fn directory_action_last_wins_cancels_walk_on_d_read_and_d_skip() {
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            (".git/HEAD", "ref\n"),
            (".gitignore", "skip.txt\n"),
            ("skip.txt", "NEEDLE\n"),
            ("keep.txt", "NEEDLE\n"),
        ],
    );

    let (c_skip, s_skip, _) = grep(&["-r", "-d", "skip", "NEEDLE", p(&dir)]);
    assert_eq!((c_skip, s_skip.is_empty()), (1, true), "{s_skip}");

    let (c_read, _, e_read) = grep(&["-r", "-d", "read", "NEEDLE", p(&dir)]);
    assert_eq!(c_read, 2);
    assert_out(&e_read, &["Is a directory"], &[]);

    let (c_rec, s_rec, _) = grep(&["-d", "read", "-r", "NEEDLE", p(&dir)]);
    assert_eq!(c_rec, 0);
    assert_out(
        &s_rec,
        &["keep.txt", "skipped 1 ignored entry"],
        &["skip.txt"],
    );
}

#[test]
fn nofollow_vs_dereference_recursive_symlinks_and_loop_error() {
    let dir = tempfile::tempdir().unwrap();
    let (real, sub_dir) = (dir.path().join("real"), dir.path().join("sub"));
    fs::create_dir(&real).unwrap();
    fs::create_dir(&sub_dir).unwrap();
    fs::write(real.join("t.txt"), "NEEDLE\n").unwrap();
    symlink(&real, sub_dir.join("nested_dir")).unwrap();
    symlink(real.join("t.txt"), sub_dir.join("nested_file.txt")).unwrap();
    symlink(&sub_dir, sub_dir.join("loop_back")).unwrap();
    let sub_s = sub_dir.to_str().unwrap();

    let (c_r, s_r, e_r) = grep(&["-r", "NEEDLE", sub_s]);
    assert_eq!((c_r, s_r.is_empty(), e_r.is_empty()), (1, true, true));

    let (c_big, s_big, e_big) = grep(&["-R", "NEEDLE", sub_s]);
    assert_eq!(c_big, 2, "stderr={e_big}");
    assert_out(
        &s_big,
        &["nested_file.txt", "nested_dir/t.txt"],
        &["[rtk] skipped"],
    );
    assert_out(&e_big, &["recursive directory loop"], &[]);

    let root_link = dir.path().join("cli_root_link");
    symlink(&real, &root_link).unwrap();
    let (c_rl, s_rl, _) = grep(&["-rn", "NEEDLE", root_link.to_str().unwrap()]);
    assert_eq!(c_rl, 0);
    assert_out(&s_rl, &["cli_root_link/t.txt:1:NEEDLE"], &[]);
}

#[test]
fn unreadable_dir_surfaces_stderr_and_exit_2_unless_dash_s() {
    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("secret");
    fs::create_dir(&secret).unwrap();
    fs::write(dir.path().join("ok.txt"), "NEEDLE\n").unwrap();
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();

    let (c1, s1, e1) = grep(&["-rn", "NEEDLE", p(&dir)]);
    let (c2, s2, e2) = grep(&["-rns", "NEEDLE", p(&dir)]);
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o755)).unwrap();

    assert_eq!(c1, 2);
    assert_out(&s1, &["ok.txt"], &["[rtk] skipped"]);
    assert_out(&e1, &["secret"], &[]);
    assert_eq!(c2, 2);
    assert_out(&s2, &["ok.txt"], &["[rtk] skipped"]);
    assert!(e2.is_empty(), "-s must suppress walk stderr: {e2}");
}

#[test]
fn mixed_dir_and_nonexistent_operand_preserves_native_error() {
    let dir = tempfile::tempdir().unwrap();
    write_files(dir.path(), &[("ok.txt", "NEEDLE\n")]);
    let (code, out, err) = grep(&["-rn", "NEEDLE", p(&dir), &sub(&dir, "nope.txt")]);
    assert_eq!(code, 2);
    assert_out(&out, &["ok.txt"], &[]);
    assert_out(&err, &["No such file"], &[]);
}

#[test]
fn zero_remaining_files_and_ignored_only_matches_emit_disclosure_and_exit_1() {
    let d1 = tempfile::tempdir().unwrap();
    write_files(d1.path(), &[("node_modules/only.js", "NEEDLE\n")]);
    for flags in [&["-rn", "NEEDLE", p(&d1)][..], &["-rl", "NEEDLE", p(&d1)]] {
        let (c, s, _) = grep(flags);
        assert_eq!(c, 1);
        assert_out(&s, &["skipped 1 ignored entry", "rtk bypass grep"], &[]);
    }
    let (cq, sq, eq) = grep(&["-rq", "NEEDLE", p(&d1)]);
    assert_eq!((cq, sq.is_empty(), eq.is_empty()), (1, true, true));

    let (cn, sn, en) = grep(&["-r", "--null", "NEEDLE", p(&d1)]);
    assert_eq!((cn, sn.is_empty()), (1, true));
    assert_out(&en, &["skipped 1 ignored entry"], &[]);

    let d2 = tempfile::tempdir().unwrap();
    write_files(
        d2.path(),
        &[
            (".git/HEAD", "ref\n"),
            (".gitignore", "*\n"),
            ("only.txt", "NEEDLE\n"),
        ],
    );
    let (c2, s2, _) = grep(&["-rn", "NEEDLE", p(&d2)]);
    assert_eq!(c2, 1);
    assert_out(&s2, &["skipped 2 ignored entries", "rtk bypass grep"], &[]);

    let d3 = tempfile::tempdir().unwrap();
    write_files(
        d3.path(),
        &[
            (".git/HEAD", "ref\n"),
            (".gitignore", "secret.txt\n"),
            ("clean.txt", "nope\n"),
            ("secret.txt", "NEEDLE\n"),
        ],
    );
    let (c3, s3, _) = grep(&["-rn", "NEEDLE", p(&d3)]);
    assert_eq!(c3, 1);
    assert_out(&s3, &["skipped 1 ignored entry", "rtk bypass grep"], &[]);
}

#[test]
fn format_passthrough_modes_honor_gitignore_h_guard_fold_quiet_and_null() {
    // True 1-walked-file dir (`node_modules/` pruned -> 1 file passed to grep): `-H` keeps `FILE:`.
    let solo = tempfile::tempdir().unwrap();
    write_files(
        solo.path(),
        &[
            ("node_modules/ignored.js", "NEEDLE\n"),
            ("solo.rs", "NEEDLE\n"),
        ],
    );
    let (c_rc, s_rc, _) = grep(&["-rc", "NEEDLE", p(&solo)]);
    assert_eq!(c_rc, 0);
    assert_out(
        &s_rc,
        &["solo.rs:1", "skipped 1 ignored entry"],
        &["node_modules"],
    );
    let (c_ro, s_ro, _) = grep(&["-ro", "NEEDLE", p(&solo)]);
    assert_eq!(c_ro, 0);
    assert_out(&s_ro, &["solo.rs:NEEDLE", "skipped 1 ignored entry"], &[]);

    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            (".git/HEAD", "ref\n"),
            (".gitignore", "ignored.rs\n"),
            ("sub/only.rs", "NEEDLE\n"),
            ("ignored.rs", "NEEDLE\n"),
        ],
    );

    let (c_rch, s_rch, _) = grep(&["-rch", "NEEDLE", p(&dir)]);
    assert_eq!(c_rch, 0);
    assert!(s_rch.starts_with("1\n"), "{s_rch}");

    for q in [
        &["-rq", "NEEDLE", p(&dir)][..],
        &["-r", "--silent", "ABSENT", p(&dir)],
    ] {
        let (_, sq, eq) = grep(q);
        assert!(sq.is_empty() && eq.is_empty(), "{q:?}");
    }

    // Portable `--null` (on macOS BSD grep `-Z` is `--decompress`); `-rlZ` & `-rz` on Linux.
    let null_flags: &[&[&str]] = &[
        &["-rl", "--null"],
        #[cfg(target_os = "linux")]
        &["-rlZ"],
        #[cfg(target_os = "linux")]
        &["-rz"],
    ];
    for flags in null_flags {
        let mut args = flags.to_vec();
        args.extend_from_slice(&["NEEDLE", p(&dir)]);
        let out = grep_raw(&args);
        assert_eq!(out.status.code(), Some(0), "{args:?}");
        assert!(out.stdout.contains(&0), "{args:?}");
        assert_out(
            &String::from_utf8_lossy(&out.stdout),
            &[],
            &["[rtk] skipped"],
        );
        assert_out(
            &String::from_utf8_lossy(&out.stderr),
            &["skipped 1 ignored entry"],
            &[],
        );
    }

    write_files(
        dir.path(),
        &[
            ("sub/two.rs", "NEEDLE\n"),
            ("sub/no1.rs", "x\n"),
            ("sub/no2.rs", "x\n"),
        ],
    );
    let (c_rl, s_rl, _) = grep(&["-rl", "NEEDLE", p(&dir)]);
    assert_eq!(c_rl, 0);
    assert_out(
        &s_rl,
        &["(2 files)\n", "skipped 1 ignored entry"],
        &["ignored.rs"],
    );

    let (c_l, s_l, _) = grep(&["-rL", "NEEDLE", p(&dir)]);
    assert_eq!(c_l, 0);
    assert_out(
        &s_l,
        &["no1.rs", "no2.rs", "skipped 1 ignored entry"],
        &["ignored.rs"],
    );
}

#[test]
fn pattern_file_dash_f_and_dash_f_stdin_honor_gitignore() {
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            (".git/HEAD", "ref\n"),
            (".gitignore", "skip.rs\n"),
            ("keep.rs", "ALPHA_TOKEN\n"),
            ("skip.rs", "ALPHA_TOKEN\n"),
        ],
    );
    let pats = tempfile::tempdir().unwrap();
    write_files(pats.path(), &[("pats.txt", "ALPHA_TOKEN\n")]);

    let (c1, s1, _) = grep(&["-rn", "-f", &sub(&pats, "pats.txt"), p(&dir)]);
    assert_eq!(c1, 0);
    assert_out(
        &s1,
        &["keep.rs:1:ALPHA_TOKEN", "skipped 1 ignored entry"],
        &["skip.rs"],
    );

    let (c2, s2, _) = run_stdin(
        dir.path(),
        &["grep", "-rn", "-f", "-", p(&dir)],
        b"ALPHA_TOKEN\n",
    );
    assert_eq!(c2, 0);
    assert_out(
        &s2,
        &["keep.rs:1:ALPHA_TOKEN", "skipped 1 ignored entry"],
        &["skip.rs"],
    );
}

#[test]
fn piped_stdin_with_recursive_no_path_walks_cwd_not_stdin() {
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            (".git/HEAD", "ref\n"),
            (".gitignore", "skip.txt\n"),
            ("cwd.txt", "NEEDLE from cwd\n"),
            ("skip.txt", "NEEDLE from ignored\n"),
        ],
    );

    let (c1, s1, _) = run_stdin(
        dir.path(),
        &["grep", "-rn", "NEEDLE"],
        b"NEEDLE from stdin\n",
    );
    assert_eq!(c1, 0);
    assert_out(
        &s1,
        &["cwd.txt:1:NEEDLE from cwd", "skipped 1 ignored entry"],
        &["from stdin", "from ignored"],
    );

    let (c2, s2, _) = run_stdin(
        dir.path(),
        &["grep", "-r", "NEEDLE", "-"],
        b"NEEDLE from stdin\n",
    );
    assert_eq!(c2, 0);
    assert_out(&s2, &["NEEDLE from stdin"], &["from cwd"]);
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn non_utf8_filename_is_searched_during_recursive_walk() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join(OsStr::from_bytes(b"file_\xff_name.txt")),
        "NEEDLE_RAW\n",
    )
    .unwrap();
    let (code, out, _) = grep(&["-rn", "NEEDLE_RAW", p(&dir)]);
    assert_eq!(code, 0);
    assert_out(&out, &["NEEDLE_RAW"], &[]);
}

#[test]
fn busybox_and_unparsed_fallbacks_rerun_over_walked_files_not_unwalked_args() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    write_files(
        &repo,
        &[
            (".git/HEAD", "ref\n"),
            (".gitignore", "ignored.txt\n"),
            ("keep.txt", "NEEDLE_BB\n"),
            ("ignored.txt", "NEEDLE_BB\n"),
        ],
    );
    let repo_s = repo.to_str().unwrap();

    // 1) BusyBox shim rejecting `--null` / `--line-buffered` (#5192).
    let bb_script = "#!/bin/sh\nfor a in \"$@\"; do case \"$a\" in --line-buffered|--null) echo \"/bin/grep: unrecognized option: ${a#--}\" >&2; exit 2 ;; esac; done\nexec \"$RTK_TEST_REAL_GREP\" \"$@\"\n";
    let (c1, s1, e1) = run_cmd(
        rtk_with_grep_shim(&dir.path().join("bin_bb"), bb_script).args([
            "grep",
            "-rn",
            "NEEDLE_BB",
            repo_s,
        ]),
    );
    assert_eq!(c1, 0, "stderr={e1}");
    assert_out(
        &s1,
        &["keep.txt:1:NEEDLE_BB", "skipped 1 ignored entry"],
        &["ignored.txt"],
    );

    // 2) Portable unparsed-shape shim (`unparsed_signal > 0` on `--null` -> walked passthrough).
    let unp_script = "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = \"--null\" ] && { echo UNPARSED_FIRST_PASS; exit 0; }; done\nexec \"$RTK_TEST_REAL_GREP\" \"$@\"\n";
    let (c2, s2, e2) = run_cmd(
        rtk_with_grep_shim(&dir.path().join("bin_unp"), unp_script).args([
            "grep",
            "-rn",
            "NEEDLE_BB",
            repo_s,
        ]),
    );
    assert_eq!(c2, 0, "stderr={e2}");
    assert_out(
        &s2,
        &["keep.txt:1:NEEDLE_BB", "skipped 1 ignored entry"],
        &["UNPARSED_FIRST_PASS", "ignored.txt"],
    );
}

#[test]
fn large_tree_exceeding_chunk_budget_spans_multiple_chunks_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            (".git/HEAD", "ref\n"),
            (".gitignore", "ignored_dir/\n"),
            ("ignored_dir/bad.txt", "CHUNK_NEEDLE\n"),
        ],
    );
    let pad = "a".repeat(60);
    for i in 0..1200 {
        let body = if i == 0 || i == 1199 {
            format!("pre_{i}\nCHUNK_NEEDLE_{i}\npost_{i}\n")
        } else {
            "filler\n".into()
        };
        fs::write(dir.path().join(format!("f_{i:04}_{pad}.txt")), body).unwrap();
    }

    let (c1, s1, _) = grep(&["-rn", "-C1", "CHUNK_NEEDLE", p(&dir)]);
    assert_eq!(c1, 0);
    assert_out(
        &s1,
        &[
            "CHUNK_NEEDLE_0",
            "CHUNK_NEEDLE_1199",
            "\n--\n",
            "skipped 1 ignored entry",
        ],
        &["ignored_dir"],
    );

    let (c2, s2, _) = grep(&["-rl", "CHUNK_NEEDLE", p(&dir)]);
    assert_eq!(c2, 0);
    assert_out(
        &s2,
        &[
            "(2 files)\n",
            "f_0000_",
            "f_1199_",
            "skipped 1 ignored entry",
        ],
        &["ignored_dir"],
    );

    // Multi-chunk invocation errors short-circuit after chunk 1: error printed ONCE, no disclosure.
    for bad in [&["-rn", "[", p(&dir)][..], &["-rl", "[", p(&dir)]] {
        let (code, out, err) = grep(bad);
        assert_eq!((code, out.is_empty()), (2, true), "{bad:?}: {out}");
        assert_eq!(
            err.trim().lines().count(),
            1,
            "printed more than once ({bad:?}):\n{err}"
        );
    }
    let (cb, sb, eb) = grep(&["-rn", "--bogus-flag-xyz", "CHUNK_NEEDLE", p(&dir)]);
    assert_eq!((cb, sb.is_empty()), (2, true), "{sb}");
    assert_eq!(eb.matches("--bogus-flag-xyz").count(), 1, "{eb}");
}

#[test]
fn uncapped_walked_grep_does_not_book_negative_savings_in_history_db() {
    let dir = tempfile::tempdir().unwrap();
    write_files(
        dir.path(),
        &[
            (".git/HEAD", "ref\n"),
            (".gitignore", "ignored.log\n"),
            ("keep.rs", "NEEDLE\n"),
            ("ignored.log", "NEEDLE\n"),
        ],
    );
    let db = dir.path().join("history.db");
    let mut cmd = rtk();
    cmd.env("RTK_DB_PATH", &db)
        .args(["grep", "-rn", "NEEDLE", p(&dir)]);
    let (code, out, _) = run_cmd(&mut cmd);
    assert_eq!(code, 0);
    assert_out(&out, &["keep.rs:1:NEEDLE", "skipped 1 ignored entry"], &[]);

    let conn = Connection::open(&db).expect("open history.db");
    let (count, input, output, saved): (i64, i64, i64, i64) = conn
        .query_row(
            "SELECT COUNT(*), MAX(input_tokens), MAX(output_tokens), MAX(saved_tokens) FROM commands",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .expect("query commands row");
    assert_eq!(count, 1);
    assert!(
        saved >= 0 && output <= input,
        "negative savings: in={input} out={output} saved={saved}"
    );
}
