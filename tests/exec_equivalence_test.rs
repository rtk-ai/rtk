//! Does the rewritten command run the same programs, on the same input, as the
//! one it replaced?
//!
//! Every other test here compares the rewriter against an expectation somebody
//! wrote down, so a mistake in the author's model of shell grammar sits on both
//! sides and agrees with itself. Here bash decides. Recording stubs sit ahead of
//! everything on `PATH`, the original and the rewritten command are each run,
//! and what actually executed has to match.
//!
//! The `rtk` stub runs the command it wraps and marks its output, which is what
//! the real one does in miniature. So a rewrite at a command position changes
//! nothing that is compared, while a rewrite reaching inside a substitution
//! changes the text the outer command was built from — visibly.
//!
//! What this does not check:
//!
//!   - Whether a rewrite happened at all. A command RTK declines runs
//!     identically, so coverage belongs to other tests.
//!   - Plumbing. Stubs record their arguments, not where their file descriptors
//!     point, so a dropped redirect is invisible here.
//!   - A rewrite that *translates* rather than wraps. `head -5 f` becomes
//!     `rtk read f --head-lines 5` — a different program with reordered
//!     operands — and "the same programs ran" cannot be the test for that.
//!     Those belong in `registry.rs`'s own assertions.
//!
//! A case whose programs are all unstubbed would record nothing on either side
//! and pass while testing nothing, so every trace is required to be non-empty.
//! That is what keeps the third item above from quietly becoming the first two.
//!
//! Unix only, skipped where there is no `bash`.
#![cfg(unix)]

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

/// `echo` is a shell builtin, so a stub by that name is never reached — the
/// outer command of a substitution has to be one bash looks up on `PATH`, which
/// is what `sink` is for.
const STUBS: &[&str] = &[
    "cargo", "cat", "diff", "gh", "git", "grep", "ls", "php", "pnpm", "printenv", "psql", "pytest",
    "rm", "sink", "tail", "tee",
];

static NEXT_ID: AtomicUsize = AtomicUsize::new(0);

struct Oracle {
    bin: PathBuf,
    root: PathBuf,
    /// Whether this bash takes a `case` pattern without an opening parenthesis
    /// inside `$( )`. bash 3.2, which is what macOS ships as `/bin/bash`, reports
    /// a syntax error at the first `;;`, so the line runs nothing.
    reads_case_in_substitution: bool,
    /// Whether a bounded read is available, and so whether what a process
    /// substitution carries can be compared at all. `timeout` is coreutils;
    /// macOS does not ship it.
    reads_fd_contents: bool,
}

impl Oracle {
    fn new() -> Option<Self> {
        if common::native_command("bash")
            .arg("-c")
            .arg("true")
            .output()
            .is_err()
        {
            eprintln!("skipped: no bash on this host");
            return None;
        }
        let reads_case_in_substitution = common::native_command("bash")
            .args(["-c", "x=$(case x in a) true;; esac)"])
            .output()
            .is_ok_and(|o| o.status.success());
        let reads_fd_contents = common::native_command("bash")
            .args(["-c", "command -v timeout"])
            .output()
            .is_ok_and(|o| o.status.success());

        // One directory per instance: cargo runs these tests concurrently, and
        // rewriting a stub another test is executing fails with ETXTBSY.
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "exec-oracle-{}",
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let bin = root.join("bin");
        fs::create_dir_all(&bin).expect("create stub dir");

        for name in STUBS {
            // An argument naming something readable is recorded by its contents
            // rather than its name: a process substitution arrives as
            // `/dev/fd/63`, where the number bash picked says nothing and what
            // it points at says everything.
            //
            // Bounded, because `>( )` hands over the writing end of a pipe: it
            // opens but never delivers, so an unbounded read waits for a writer
            // that is itself waiting for this process to finish.
            let read_arg = if reads_fd_contents {
                "rec=\"$rec <$(timeout 1 tr '\\n' ' ' < \"$a\")>\""
            } else {
                "rec=\"$rec $a\""
            };
            write_stub(
                &bin.join(name),
                &format!(
                    "#!/usr/bin/env bash\n\
                     rec=\"\"\n\
                     for a in \"$@\"; do\n\
                     \x20 if [ -r \"$a\" ] && [ ! -d \"$a\" ]; then\n\
                     \x20   {read_arg}\n\
                     \x20 else\n\
                     \x20   rec=\"$rec $a\"\n\
                     \x20 fi\n\
                     done\n\
                     printf '%s\\t%s\\t%s\\n' \"{name}\" \"$PWD\" \"$rec\" >> \"$RTK_ORACLE_LOG\"\n\
                     echo \"{name}-out\"\n"
                ),
            );
        }

        // `uv run` records its arguments like every stub, then runs the rest of
        // its words as the command they name; any other subcommand only records.
        write_stub(
            &bin.join("uv"),
            "#!/bin/bash\n\
             printf '%s\\t%s\\t%s\\n' \"uv\" \"$PWD\" \" $*\" >> \"$RTK_ORACLE_LOG\"\n\
             if [ \"$1\" = run ]; then\n\
             \x20 shift\n\
             \x20 exec \"$@\"\n\
             fi\n\
             echo \"uv-out\"\n",
        );

        // The real `rtk` runs the command and reshapes its output. This does the
        // same in miniature and records nothing of itself, so a rewrite at a
        // command position is invisible to the comparison while one that reaches
        // into a substitution is not.
        write_stub(
            &bin.join("rtk"),
            "#!/usr/bin/env bash\nout=$(\"$@\")\necho \"filtered:$out\"\n",
        );

        Some(Self {
            bin,
            root,
            reads_case_in_substitution,
            reads_fd_contents,
        })
    }

    /// Which programs `cmd` ran, with what arguments and working directory.
    ///
    /// A set, because the stages of a pipeline run concurrently and reach the
    /// log in whatever order they are scheduled; the question is what ran, not
    /// what finished first.
    fn trace(&self, cmd: &str) -> BTreeSet<String> {
        let log = self
            .root
            .join(format!("trace-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed)));
        fs::write(&log, "").expect("create log");
        // In the environment an rtk child gets and in the oracle's own directory, so an
        // exported function, a `BASH_ENV` file or the contributor's working directory
        // cannot put a real `git` ahead of the stub.
        common::native_command("bash")
            .arg("-c")
            .arg(cmd)
            .current_dir(&self.root)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.bin.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("RTK_ORACLE_LOG", &log)
            .env_remove("X")
            .output()
            .expect("run bash");
        fs::read_to_string(&log)
            .expect("read log")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// `rtk rewrite cmd` against a home holding `config` (both the Linux and the
    /// macOS config directory), as `None` when the line is left as written.
    fn rewrite_with(&self, cmd: &str, config: &str) -> Option<String> {
        let home = self
            .root
            .join(format!("home-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed)));
        for dir in [
            home.join(".config").join("rtk"),
            home.join("Library").join("Application Support").join("rtk"),
        ] {
            fs::create_dir_all(&dir).expect("config dir");
            fs::write(dir.join("config.toml"), config).expect("config");
        }
        let out = common::rtk_command()
            .args(["rewrite", cmd])
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local").join("share"))
            .env("RTK_DB_PATH", home.join("rtk.db"))
            .env("RTK_TELEMETRY_DISABLED", "1")
            .env("RTK_DISABLE_TRACKING", "1")
            .stdin(Stdio::null())
            .output()
            .expect("run rtk rewrite");
        let rewritten = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!rewritten.is_empty()).then_some(rewritten)
    }

    fn rewrite(&self, cmd: &str) -> String {
        let out = common::rtk_command()
            .args(["rewrite", cmd])
            .output()
            .expect("run rtk rewrite");
        // 1 is "nothing to rewrite"; 0 and 3 print the rewrite. Anything else is a crash or a
        // deny, and comparing the command with itself would hide it.
        match out.status.code() {
            Some(1) => cmd.to_string(),
            Some(0 | 3) => String::from_utf8_lossy(&out.stdout).trim().to_string(),
            code => panic!("rtk rewrite {cmd:?} exited {code:?}"),
        }
    }
}

fn write_stub(path: &Path, body: &str) {
    fs::write(path, body).expect("write stub");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod stub");
}

#[test]
fn a_rewrite_runs_the_same_programs() {
    let Some(oracle) = Oracle::new() else {
        return;
    };
    assert_ne!(
        oracle.rewrite("foo=bar git status"),
        "foo=bar git status",
        "the rewriter changed nothing, so every case below would compare a command with itself"
    );
    for cmd in [
        "(git status)",
        "(git status; cargo build)",
        "cargo build 2>&1 | tail -1",
        "cargo build | grep x",
        "cd / && git status",
        "D='# shellcheck disable=SC2034'; git status",
        "D='# shellcheck disable=SC2034'; sink \"$D\"",
        "git status",
        "git status & wait",
        "git status && cargo build",
        "git status; cargo build",
        "ls {a,b}.txt",
        "sink $( (ls) && git status )",
        "sink $(git status && cargo build)",
        "time (cargo build)",
        // Bash assigns a lowercase name just the same.
        "d='# shellcheck disable=SC2034'; git status",
        "d='# shellcheck disable=SC2034'; sink \"$d\"",
        "foo+=x git status && cargo build",
        "foo=bar git status",
        // An escaped blank belongs to the value: this runs `status`, not `git`.
        "cargo build; FOO=a\\ git status",
        // A blank inside an array, an expansion or a substitution is part of the value.
        "a=(git diff --stat); \"${a[@]}\"",
        "x=$(git status) cargo build",
        "x=${y:-git diff x}; sink \"$x\"",
        "x=${y:-z} git status",
    ]
    .into_iter()
    .chain(
        // A `)` that closes a `case` pattern is not the one that closes the substitution.
        ["a=$(case x in a) git status;; esac) git diff"]
            .into_iter()
            .filter(|_| oracle.reads_case_in_substitution),
    )
    .chain(
        // Only meaningful where a bounded read is available; without it the
        // stub records the `/dev/fd/N` path, which is the same either way.
        [
            "diff <(git status) <(cargo build)",
            "tee >(cargo build) < /dev/null",
        ]
        .into_iter()
        .filter(|_| oracle.reads_fd_contents),
    ) {
        let rewritten = oracle.rewrite(cmd);
        let before = oracle.trace(cmd);
        assert!(
            !before.is_empty(),
            "{cmd:?} ran nothing a stub recorded, so comparing it proves nothing"
        );
        // A command the rewrite leaves alone is compared with itself: nothing to run twice.
        if rewritten == cmd {
            continue;
        }
        assert_eq!(
            before,
            oracle.trace(&rewritten),
            "rewriting {cmd:?} to {rewritten:?} changed what ran"
        );
    }
}

/// A test that can only pass proves nothing. Each of these rewrites is wrong in
/// a way this repository has actually shipped, and the oracle has to object.
#[test]
fn the_oracle_objects_to_a_rewrite_that_changes_what_runs() {
    let Some(oracle) = Oracle::new() else {
        return;
    };
    for (original, corrupted, what) in [
        (
            "sink $(git status && cargo build)",
            "sink $(git status && rtk cargo build)",
            "filtering inside a substitution changes the text it captures",
        ),
        (
            "D='# shellcheck disable=SC2034'; sink \"$D\"",
            "D='# rtk shellcheck disable=SC2034'; sink \"$D\"",
            "editing inside a quoted assignment changes what a later command reads",
        ),
        (
            "git status && cargo build",
            "git status && rtk cargo test",
            "rewriting one command into a different one",
        ),
    ]
    .into_iter()
    .chain(
        [(
            "diff <(git status) <(cargo build)",
            "diff <(rtk git status) <(cargo build)",
            "filtering a process substitution changes what the outer command compares",
        )]
        .into_iter()
        .filter(|_| oracle.reads_fd_contents),
    ) {
        let before = oracle.trace(original);
        assert!(
            !before.is_empty(),
            "{original:?} ran nothing a stub recorded, so comparing it proves nothing"
        );
        assert_ne!(
            before,
            oracle.trace(corrupted),
            "the oracle did not notice that {what}"
        );
    }
}

/// A command RTK leaves alone runs identically, and so does one it wraps at a
/// command position. Without this the test above could be satisfied by an
/// oracle that simply calls everything different.
#[test]
fn the_oracle_is_quiet_when_nothing_really_changed() {
    let Some(oracle) = Oracle::new() else {
        return;
    };
    assert_eq!(
        oracle.trace("(git status; cargo build)"),
        oracle.trace("(git status; rtk cargo build)"),
        "a missed rewrite runs the same programs and is not this test's business"
    );
    assert_eq!(
        oracle.trace("git status && cargo build"),
        oracle.trace("rtk git status && rtk cargo build"),
        "wrapping a command is what a rewrite is for"
    );
}

#[test]
fn the_oracle_detects_a_changed_assignment_value() {
    let Some(oracle) = Oracle::new() else {
        return;
    };
    let printenv = oracle.bin.join("printenv");
    write_stub(
        &printenv,
        "#!/usr/bin/env bash\nprintf '%s\\t%s\\t%s\\n' printenv \"$PWD\" \"${A-unset}\" >> \"$RTK_ORACLE_LOG\"\n",
    );

    let original = "A=${X:- git status x } printenv A";
    let changed = "A=${X:- rtk git status x } printenv A";
    assert_eq!(oracle.rewrite(original), original);
    let before = oracle.trace(original);
    assert!(!before.is_empty(), "the printenv stub must be reached");
    assert_ne!(
        before,
        oracle.trace(changed),
        "the assignment value changed"
    );
}

/// Whether every wrapper program `cmd` names is available on this host: the
/// stubs stand in for the wrapped programs, never for the wrappers.
fn wrappers_available(cmd: &str) -> bool {
    ["env", "nice", "nohup", "timeout"]
        .iter()
        .filter(|w| cmd.split_whitespace().any(|word| word == **w))
        .all(|w| {
            Command::new("bash")
                .args(["-c", &format!("command -v {w}")])
                .stdin(Stdio::null())
                .output()
                .is_ok_and(|o| o.status.success())
        })
}

/// Each row is `(input, config, expected rewrite)`. The rewrite is asserted
/// exactly, and the rewritten line must run what the raw one ran. A row
/// expected to be left as written compares the raw line with itself, so only
/// the expectation is checked there; a row that is rewritten must have run
/// something a stub recorded.
#[test]
fn a_rewrite_is_the_expected_one_and_runs_the_same_programs() {
    let Some(oracle) = Oracle::new() else {
        return;
    };
    let pytest = "[hooks]\nexclude_commands = [\"pytest\"]\n";
    let psql = "[hooks]\nexclude_commands = [\"psql\"]\n";
    let rows: &[(&str, &str, Option<&str>)] = &[
        ("FOO=1 git status", "", Some("FOO=1 rtk git status")),
        ("env -u A git status", "", None),
        (
            "timeout -s KILL 5 cargo test",
            "",
            Some("timeout -s KILL 5 rtk cargo test"),
        ),
        ("nice -5 pytest", "", Some("nice -5 rtk pytest")),
        ("command git status", "", Some("command rtk git status")),
        ("RTK_DISABLED=1 cargo test", "", None),
        (
            "NODE_ENV=test git status",
            "",
            Some("NODE_ENV=test rtk git status"),
        ),
        (
            "timeout -vk 5 300 cargo test",
            "",
            Some("timeout -vk 5 300 rtk cargo test"),
        ),
        (
            "timeout 5 env A=1 git status",
            "",
            Some("timeout 5 env A=1 rtk git status"),
        ),
        (
            "PRISMA_USER_CONSENT=\"yes\" pnpm install",
            "",
            Some("PRISMA_USER_CONSENT=\"yes\" rtk pnpm install"),
        ),
        ("PGPASSWORD=x psql -h localhost", psql, None),
        (
            "timeout 300 cargo test",
            "",
            Some("timeout 300 rtk cargo test"),
        ),
        ("nice -n 10 ls -la", "", Some("nice -n 10 rtk ls -la")),
        ("nohup cargo build", "", Some("nohup rtk cargo build")),
        ("nohup git status", "", Some("nohup rtk git status")),
        (
            "time git log --oneline -5",
            "",
            Some("time rtk git log --oneline -5"),
        ),
        (
            "timeout 30 gh run view 123 --log-failed",
            "",
            Some("timeout 30 rtk gh run view 123 --log-failed"),
        ),
        (
            "timeout 60 php artisan tinker",
            "",
            Some("timeout 60 rtk php artisan tinker"),
        ),
        ("timeout 5 A=1 git status", "", None),
        ("nice +5 git status", "", None),
        ("timeout 300 -s KILL git status", "", None),
        ("timeout 300 -- cargo test", "", None),
        ("time -f %e git status", "", None),
        (
            "timeout 5$UNIT git status",
            "",
            Some("timeout 5$UNIT rtk git status"),
        ),
        (
            "XRTK_DISABLED=1 git status",
            "",
            Some("XRTK_DISABLED=1 rtk git status"),
        ),
        ("uv run RTK_DISABLED=1 git status", "", None),
        ("uv run timeout 5 pytest", pytest, None),
        (
            "if true; then git status; fi",
            "",
            Some("if true; then rtk git status; fi"),
        ),
        (
            "for x in a; do git status; done",
            "",
            Some("for x in a; do rtk git status; done"),
        ),
        (
            "while false; do git status; done; git status",
            "",
            Some("while false; do rtk git status; done; rtk git status"),
        ),
    ];
    for (cmd, config, expected) in rows {
        if !wrappers_available(cmd) {
            eprintln!("skipped, a wrapper it names is not on this host: {cmd:?}");
            continue;
        }
        let rewritten = oracle.rewrite_with(cmd, config);
        assert_eq!(rewritten.as_deref(), *expected, "rewrite of {cmd:?}");
        let raw = oracle.trace(cmd);
        if expected.is_some() {
            assert!(
                !raw.is_empty(),
                "{cmd:?} ran nothing a stub recorded, so comparing it proves nothing"
            );
        }
        let rewritten = rewritten.unwrap_or_else(|| (*cmd).to_string());
        assert_eq!(
            raw,
            oracle.trace(&rewritten),
            "rewriting {cmd:?} to {rewritten:?} changed what ran"
        );
    }
}
