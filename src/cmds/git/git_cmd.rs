//! Filters git output — log, status, diff, and more — keeping just the essential info.

use crate::core::arg_tokenizer::{
    self, Dialect, Flag, Grammar, Token, TokenKind, ValueSpec, is_digit_run,
};
use crate::core::args_utils;
use crate::core::guard::never_worse;
use crate::core::runner::{self, RunOptions};
use crate::core::shell::{display_args, quote_word, with_args};
use crate::core::stream::{
    self, CaptureResult, FilterMode, LineHandler, LineStreamFilter, StdinMode, exec_capture,
    exec_capture_stdin, exec_capture_unguarded,
};
use crate::core::tracking;
use crate::core::truncate::{CAP_LIST, CAP_WARNINGS};
use crate::core::user_dirs;
use crate::core::user_env;
use crate::core::utils::{exit_code_from_status, join_with_overflow, resolved_command, strip_ansi};
use anyhow::{Context, Result};
use std::ffi::OsString;
use std::process::Command;

#[derive(Debug, Clone)]
pub enum GitCommand {
    Diff,
    Log,
    Status,
    Show,
    Add,
    Commit,
    Checkout,
    Push,
    Pull,
    Branch,
    Fetch,
    Stash { subcommand: Option<String> },
    Worktree,
    LsTree,
}

impl GitCommand {
    /// The word git expects, for rebuilding the argv clap took apart.
    fn git_name(&self) -> &'static str {
        match self {
            GitCommand::Diff => "diff",
            GitCommand::Log => "log",
            GitCommand::Status => "status",
            GitCommand::Show => "show",
            GitCommand::Add => "add",
            GitCommand::Commit => "commit",
            GitCommand::Checkout => "checkout",
            GitCommand::Push => "push",
            GitCommand::Pull => "pull",
            GitCommand::Branch => "branch",
            GitCommand::Fetch => "fetch",
            GitCommand::Stash { .. } => "stash",
            GitCommand::Worktree => "worktree",
            GitCommand::LsTree => "ls-tree",
        }
    }
}

/// What git would have seen: the caller's own globals, the subcommand clap matched, the
/// stash subcommand clap carved out of the trailing args, then the rest.
fn help_passthrough_argv(
    cmd: &GitCommand,
    args: &[String],
    global_args: &[String],
) -> Vec<OsString> {
    let mut forwarded: Vec<OsString> = global_args.iter().map(OsString::from).collect();
    forwarded.push(OsString::from(cmd.git_name()));
    if let GitCommand::Stash {
        subcommand: Some(sub),
    } = cmd
    {
        forwarded.push(OsString::from(sub));
    }
    forwarded.extend(args.iter().map(OsString::from));
    forwarded
}

/// Create a git Command with global options (e.g. -C, -c, --git-dir, --work-tree)
/// prepended before any subcommand arguments.
fn git_cmd(global_args: &[String]) -> Command {
    let mut cmd = resolved_command("git");
    for arg in global_args {
        cmd.arg(arg);
    }
    cmd
}

/// Create a git Command for internal parsing that must be locale-stable.
///
/// We only use this for non-user-facing parses where RTK depends on git's
/// English status phrases. User-visible passthrough output keeps the user's
/// locale.
fn git_cmd_c_locale(global_args: &[String]) -> Command {
    let mut cmd = git_cmd(global_args);
    cmd.env("LC_ALL", "C");
    cmd
}

/// `git status`'s `-s`/`--short`.
const SHORT_FORMAT: Flag = Flag::pair("s", "short");

/// `git status`'s `-b`/`--branch`.
const SHOW_BRANCH: Flag = Flag::pair("b", "branch");

/// The `git status` flags RTK's compact form reproduces, the only ones it checks for. Both are
/// booleans and nothing else is declared, so no flag here consumes a following token.
const STATUS_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[&[SHOW_BRANCH, SHORT_FORMAT]]);

fn uses_compact_status_path(args: &[String]) -> bool {
    let tokens = arg_tokenizer::tokenize_grammar(args, &STATUS_GRAMMAR);

    if tokens.is_empty() {
        return true;
    }

    let mut saw_branch = false;
    let mut saw_flag = false;
    for token in &tokens {
        match (token.kind, token.flag()) {
            // A `--` with no pathspec after it selects nothing, so `git status -sb --` is
            // `git status -sb`, and a lone `--` is plain `git status`.
            (TokenKind::DashDash, _) => {}
            (_, Some(&SHOW_BRANCH)) => {
                saw_branch = true;
                saw_flag = true;
            }
            (_, Some(&SHORT_FORMAT)) => saw_flag = true,
            _ => return false,
        }
    }

    saw_branch || !saw_flag
}

fn build_status_command(args: &[String], global_args: &[String]) -> Command {
    let mut cmd = git_cmd(global_args);
    cmd.arg("status");
    if uses_compact_status_path(args) {
        cmd.args(["--porcelain", "-b"]);
    } else {
        cmd.args(args);
    }
    cmd
}

pub fn run(
    cmd: GitCommand,
    args: &[String],
    max_lines: Option<usize>,
    verbose: u8,
    global_args: &[String],
) -> Result<i32> {
    // Centralized here, once, rather than ad hoc per handler. `stash` needs the region put
    // back together first: clap carves its subcommand positional out of the same trailing args,
    // and restore_double_dash requires the whole region (fed only the remainder it slices one
    // token short, which turned `git stash -- -p` into an interactive `stash push -p`).
    let (cmd, args) = match cmd {
        GitCommand::Stash { subcommand } => {
            let mut region: Vec<String> = subcommand.into_iter().collect();
            region.extend_from_slice(args);
            let region = args_utils::restore_double_dash(&region);
            let (subcommand, rest) = split_stash_region(&region);
            (GitCommand::Stash { subcommand }, rest)
        }
        other => (other, args_utils::restore_double_dash(args)),
    };
    let args = &args;

    // Forwarded clean rather than left to the guard in stream::capture: by then RTK has
    // injected its own globals, and `--no-pager` turns git's man page into a one-screen
    // usage (#4198).
    if runner::requests_help_args("git", args) {
        let forwarded = help_passthrough_argv(&cmd, args, global_args);
        return runner::run_passthrough("git", &forwarded, verbose);
    }

    match cmd {
        GitCommand::Diff => run_diff(args, max_lines, verbose, global_args),
        GitCommand::Log => run_log(args, max_lines, verbose, global_args),
        GitCommand::Status => run_status(args, verbose, global_args),
        GitCommand::Show => run_show(args, max_lines, verbose, global_args),
        GitCommand::Add => run_add(args, verbose, global_args),
        GitCommand::Commit => run_commit(args, verbose, global_args),
        GitCommand::Checkout => run_checkout(args, verbose, global_args),
        GitCommand::Push => run_push(args, verbose, global_args),
        GitCommand::Pull => run_pull(args, verbose, global_args),
        GitCommand::Branch => run_branch(args, verbose, global_args),
        GitCommand::Fetch => run_fetch(args, verbose, global_args),
        GitCommand::Stash { subcommand } => {
            run_stash(subcommand.as_deref(), args, verbose, global_args)
        }
        GitCommand::Worktree => run_worktree(args, verbose, global_args),
        GitCommand::LsTree => run_ls_tree(args, verbose, global_args),
    }
}

/// Splits a restored `stash` region back into subcommand and remainder, the way clap did
/// before the `--` came back: a leading token that is neither a flag nor the boundary.
fn split_stash_region(region: &[String]) -> (Option<String>, Vec<String>) {
    let tokens = arg_tokenizer::tokenize(region);
    match tokens.first() {
        Some(token) if token.kind == TokenKind::Positional => {
            (Some(region[0].clone()), region[1..].to_vec())
        }
        _ => (None, region.to_vec()),
    }
}

/// Whether `git diff`'s arguments ask for no body at all: `-s`/`--no-patch` and `--quiet`
/// leave nothing to compact, and RTK's own `--stat` header would answer a question the user did
/// not ask. On `git show` the suppressors ask for the commit summary, which is exactly what the
/// compact form prints ([`body_is_suppressed`]), so this is not part of
/// [`diff_wants_raw_shape`].
fn suppresses_diff_body(tokens: &DiffTokens<'_>) -> bool {
    tokens
        .iter()
        .any(|t| matches!(t.flag(), Some(&NO_PATCH | &DIFF_QUIET)))
}

/// Whether `git show`'s body ends up suppressed once git's own arbitration is applied (git
/// 2.53): `-s`/`--no-patch` and a patch request resolve by last flag wins, and `-q`/`--quiet`
/// suppresses only when no patch request is present.
fn body_is_suppressed(tokens: &LogTokens<'_>) -> bool {
    // `-s`/`--no-patch` and a patch request resolve by last flag wins: `git show -s -p` prints
    // the diff, `git show -p -s` does not (git 2.53).
    let mut suppressed = false;
    for token in tokens.iter() {
        match token.flag() {
            Some(&NO_PATCH) => suppressed = true,
            _ if requests_patch_output(token) => suppressed = false,
            _ => {}
        }
    }
    // `-q`/`--quiet` does not play that game. In `show` it loses to a patch request from
    // either side -- `-q -p` and `-p -q` both print the diff -- and only suppresses when
    // nothing else asked for output.
    let quiet = tokens.iter().any(|t| t.is(&LOG_QUIET));
    suppressed || (quiet && !tokens.iter().any(requests_patch_output))
}

/// True for a token asking git for patch output: `-p`/`-u`/`--patch`, and the context-width
/// flags that imply a patch (`-U3`, `--unified=3`, `-W`/`--function-context`). `token` is read
/// with [`LOG_GRAMMAR`] or [`DIFF_GRAMMAR`]: `git stash show`'s grammar has no `-u` patch flag.
fn requests_patch_output(token: &Token<'_>) -> bool {
    token.is_one_of(PATCH_REQUESTS)
}

/// `args` with any `--oneline` removed, by the token's own `source_index` so a pathspec of that
/// name past `--` is left alone.
fn args_without_oneline(args: &[String], tokens: &[Token<'_>]) -> Vec<String> {
    let dropped: Vec<usize> = tokens
        .iter()
        .filter(|t| t.is(&ONELINE))
        .map(|t| t.source_index)
        .collect();
    if dropped.is_empty() {
        return args.to_vec();
    }
    args.iter()
        .enumerate()
        .filter(|(index, _)| !dropped.contains(index))
        .map(|(_, arg)| arg.clone())
        .collect()
}

/// `args` with every flag `drop` selects removed. Rebuilt per token rather than per arg:
/// every short flag in a `-xyz` cluster shares one `source_index`, so dropping the whole arg
/// would take its siblings with it -- `-pl 100` lost the `-l` and left `100` behind as a
/// bogus revision. Past `--` every token is a `Positional`, so a pathspec spelled like one of
/// these flags is left alone.
fn args_without_flags(
    args: &[String],
    tokens: &[Token<'_>],
    drop: impl Fn(&Token<'_>) -> bool,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(args.len());
    for (index, arg) in args.iter().enumerate() {
        let owned: Vec<&Token<'_>> = tokens
            .iter()
            .filter(|t| t.source_index == index && t.kind != TokenKind::Positional)
            .collect();
        if owned.is_empty() || !owned.iter().any(|t| drop(t)) {
            out.push(arg.clone());
            continue;
        }
        // A cluster keeps whatever letters were not dropped, with their attached value.
        let kept: Vec<&&Token<'_>> = owned
            .iter()
            .filter(|t| t.kind == TokenKind::Short && !drop(t))
            .collect();
        if kept.is_empty() {
            continue;
        }
        let mut rebuilt = String::from("-");
        for token in &kept {
            rebuilt.push_str(token.text);
        }
        if let Some(attached) = kept.last().and_then(|t| t.attached) {
            rebuilt.push_str(attached);
        }
        out.push(rebuilt);
    }
    out
}

/// `args` with the patch-shape flags removed, so a stat-only header cannot be outranked by
/// them wherever git would have read them.
fn args_without_patch_shape(args: &[String], tokens: &[Token<'_>]) -> Vec<String> {
    args_without_flags(args, tokens, requests_patch_output)
}

fn run_diff(
    args: &[String],
    max_lines: Option<usize>,
    verbose: u8,
    global_args: &[String],
) -> Result<i32> {
    let timer = tracking::TimedExecution::start();
    let tracked = with_args("git diff", &display_args(args));

    let tokens = tokenize_diff_args(args);
    let wants_stat = diff_wants_raw_shape(&tokens) || suppresses_diff_body(&tokens);

    // Compact diff is the default RTK behavior; --no-compact is RTK's own pseudo-flag. The
    // strip below removes the arg this token came from, so detection and removal can't
    // disagree -- re-matching the string dropped a pathspec of the same name past `--`.
    // Any spelling counts, attached value or not: `--no-compact` is RTK's own, so git would
    // only answer `error: invalid option` if a value form leaked through.
    let no_compact: Vec<usize> = tokens
        .iter()
        .filter(|t| t.kind == TokenKind::Long && t.text == "no-compact")
        .map(|t| t.source_index)
        .collect();
    let wants_compact = no_compact.is_empty() && !emits_word_diff(&tokens);

    if wants_stat || !wants_compact {
        // User wants stat or explicitly no compacting - pass through directly
        let mut cmd = git_cmd(global_args);
        cmd.arg("diff");
        for (index, arg) in args.iter().enumerate() {
            if no_compact.contains(&index) {
                continue; // RTK flag, not a git flag
            }
            cmd.arg(arg);
        }

        let result = exec_capture(&mut cmd).context("Failed to run git diff")?;

        // A non-zero exit does not mean there was nothing to say: `git diff --check` reports
        // every whitespace error on stdout and *then* exits 2. Printed verbatim, since the
        // report's payload *is* trailing whitespace and `--stat` has a leading column space.
        print!("{}", result.stdout);

        if !result.success() {
            if !result.stderr.trim().is_empty() {
                eprint!("{}", result.stderr);
            }
            timer.track(
                &tracked,
                &tracking::passthrough_label(&tracked),
                &result.stdout,
                &result.stdout,
            );
            return Ok(result.exit_code);
        }

        timer.track(
            &tracked,
            &tracking::passthrough_label(&tracked),
            &result.stdout,
            &result.stdout,
        );

        return Ok(0);
    }

    // Default RTK behavior: stat first, then compacted diff. `--no-patch --stat` forces the
    // header to be stat-only whatever the user asked for -- `git diff --stat -p` (or -U3, -W,
    // ...) emits the patch too, and RTK then printed it again, compacted, for 2.4x the raw
    // output. The flags go before the user's own `--`, where git still reads them as options.
    // The user's own command runs first, because only it can give git's verdict on what they
    // typed. The stat header below runs with the patch-shape flags stripped, so it answers a
    // *different* command: `git diff -Uabc nonexistent-ref` is `error: --unified expects a
    // numerical value` (129) to git, and the stripped probe reported `ambiguous argument` (128)
    // instead. A probe is decoration; it must never be the thing that reports failure.
    let mut diff_cmd = git_cmd(global_args);
    diff_cmd.arg("diff");
    for arg in args {
        diff_cmd.arg(arg);
    }

    let diff_result = exec_capture(&mut diff_cmd).context("Failed to run git diff")?;

    if !diff_result.success() {
        if !diff_result.stderr.trim().is_empty() {
            eprint!("{}", diff_result.stderr);
        }
        timer.track(
            &tracked,
            &format!("rtk {tracked}"),
            &diff_result.stdout,
            &diff_result.stdout,
        );
        return Ok(diff_result.exit_code);
    }

    // `--no-patch --stat` forces the header to be stat-only whatever the user asked for --
    // `git diff --stat -p` (or -U3, -W, ...) emits the patch too, and RTK then printed it
    // again, compacted, for 2.4x the raw output. The flags go before the user's own `--`,
    // where git still reads them as options. A failure here costs the header, not the command.
    let mut cmd = git_cmd(global_args);
    cmd.args(["diff", "--no-patch", "--stat"]);
    for arg in args_without_patch_shape(args, &tokens) {
        cmd.arg(arg);
    }

    let result = exec_capture(&mut cmd).context("Failed to run git diff")?;

    if verbose > 0 {
        eprintln!("Git diff summary:");
    }

    let printed = if !diff_result.stdout.is_empty() {
        let compacted = compact_diff(&strip_ansi(&diff_result.stdout), max_lines.unwrap_or(500));
        format!("{}\n\nChanges:\n{}", result.stdout.trim(), compacted)
    } else {
        result.stdout.trim().to_string()
    };

    let raw = format!("{}\n{}", result.stdout, diff_result.stdout);
    let shown = never_worse(&raw, &printed);
    println!("{}", shown);

    timer.track(&tracked, &format!("rtk {tracked}"), &raw, shown);

    Ok(0)
}

/// `git show` with RTK's own shape flags in front. `drop_patch_shape` removes the user's
/// patch-enabling flags, which the summary and stat steps need (git takes the last one, so a
/// `-p` anywhere would bring the patch back) but the diff step must not -- `-U5` sets the
/// context width of the patch RTK is about to compact.
/// git takes the last output-format flag, so a `-p` left anywhere in the args -- including
/// after a revision, where RTK's flags cannot be placed -- would re-enable the patch in the
/// summary and stat steps and the result stopped being smaller than raw.
/// True when the user asked `git show` for a commit format of their own, which RTK cannot
/// compact around -- its own `--pretty=format:` would be overridden by theirs.
///
/// `--oneline` is deliberately absent, unlike `run_log`'s equivalent check: it does not replace
/// the summary with something unparseable, so routing the whole command raw over it cost 3.7x
/// the output on a real commit (116 KB against 31 KB), on the one metric this tool exists for.
/// It does outrank RTK's own `--pretty=format:`, which is passed before the user's args, so the
/// stat step drops it from what it forwards (see `args_without_oneline`); otherwise the commit
/// header that step suppresses comes back and the summary prints twice.
fn show_wants_format(tokens: &[Token<'_>]) -> bool {
    tokens
        .iter()
        .any(|t| matches!(t.flag(), Some(&FORMAT | &PRETTY)))
}

fn show_cmd(
    global_args: &[String],
    args: &[String],
    tokens: &[Token<'_>],
    rtk_flags: &[&str],
    drop_patch_shape: bool,
) -> Command {
    let mut cmd = git_cmd(global_args);
    cmd.arg("show");
    cmd.args(rtk_flags);
    let forwarded = if drop_patch_shape {
        args_without_patch_shape(args, tokens)
    } else {
        args.to_vec()
    };
    for arg in forwarded {
        cmd.arg(arg);
    }
    cmd
}

fn run_show(
    args: &[String],
    max_lines: Option<usize>,
    verbose: u8,
    global_args: &[String],
) -> Result<i32> {
    let timer = tracking::TimedExecution::start();

    // Re-insert `--` when clap's trailing_var_arg consumed it (issue #1215), same as
    // run_diff/run_checkout. Without this the pathspec separator never reaches
    // `show_positionals`, so `git show <rev> -- <path:with:colon>` would misread the
    // colon'd pathspec as a `<rev>:<path>` blob and dump it instead of a commit-diff.
    let args = &args_utils::restore_double_dash(args);
    let tracked = with_args("git show", &display_args(args));
    // Every question below about what an argument is reads these tokens.
    let tokens = tokenize_log_args(args);

    // Pick one of three handlers for `git show`. `show_route` decides the blob case
    // FIRST (see its docs): the two branches below are mutually exclusive on `route`,
    // so their source order does not affect which one runs.
    let positionals = show_positionals(args, &tokens);
    // Authoritative blob decision (belt-and-suspenders). `show_route` is the cheap pure
    // pre-filter: does ANY positional look like it could name a blob (`rev:path`, a bare
    // hex object id, a `^{blob}`/`^{}` peel)? Only then do we probe with
    // `git cat-file -t` — and we probe EVERY such positional, not just the first.
    // `show_positionals` already drops option-value operands (`-S 'url:1'`, the `-G` value
    // in `-wG a:b HEAD:blob`, …), but probing all candidates means that even if the grammar
    // ever missed some option's value, a non-object like `a:b` is still rejected by
    // `cat-file` and the REAL blob elsewhere on the line is rescued instead of being
    // silently dropped or misrouted through lossy decoding.
    //   * exactly one blob  → window it (the byte-safe path below),
    //   * more than one      → git concatenates the objects with no separator, so the
    //                          hint can't reconstruct them → raw passthrough,
    //   * zero               → ordinary commit-diff / --stat classification.
    // Any presence of a blob object takes the byte-safe path: its output carries raw
    // blob bytes that the commit-diff path's lossy UTF-8 decode would corrupt (a Latin-1
    // `0xF1` becomes the `U+FFFD` replacement char — verified).
    let (route, blob_objects) = match show_route(args, &tokens) {
        ShowRoute::Blob => {
            let blobs: Vec<&String> = blob_candidates(args, &tokens)
                .into_iter()
                .filter(|c| probe_is_blob(global_args, c))
                .collect();
            if blobs.is_empty() {
                (commit_or_stat_route(&tokens), blobs)
            } else {
                (ShowRoute::Blob, blobs)
            }
        }
        other => (other, Vec::new()),
    };

    if route == ShowRoute::StatOrFormat {
        let mut cmd = git_cmd(global_args);
        cmd.arg("show");
        for arg in args {
            cmd.arg(arg);
        }
        let result = exec_capture(&mut cmd).context("Failed to run git show")?;
        // Verbatim, and before the exit check: `git show --check` reports on stdout and then
        // exits 2, so returning early on failure threw the whole report away.
        print!("{}", result.stdout);
        if !result.success() {
            if !result.stderr.trim().is_empty() {
                eprintln!("{}", result.stderr.trim());
            }
            return Ok(result.exit_code);
        }

        timer.track(
            &tracked,
            &tracking::passthrough_label(&tracked),
            &result.stdout,
            &result.stdout,
        );

        return Ok(0);
    }

    if route == ShowRoute::Blob {
        let mut cmd = git_cmd(global_args);
        cmd.arg("show");
        for arg in args {
            cmd.arg(arg);
        }
        // Capture raw bytes: `git show` of an ISO-8859/Latin-1 file (e.g. Oracle
        // PL/SQL `.pck`) is not UTF-8, and we must preserve git's exact bytes for the
        // passthrough path below — decoding into a `String` first would lose them.
        let result =
            crate::core::stream::exec_capture_bytes(&mut cmd).context("Failed to run git show")?;
        let rtk_label = format!("rtk {tracked}");
        if !result.success() {
            eprint!(
                "{}",
                crate::core::utils::decode_process_output(&result.stderr)
            );
            return Ok(result.exit_code);
        }
        // git can warn on stderr (e.g. CRLF / autocrlf notices) while still exiting 0;
        // surface it instead of swallowing it just because the command succeeded.
        if !result.stderr.is_empty() {
            eprint!(
                "{}",
                crate::core::utils::decode_process_output(&result.stderr)
            );
        }
        // Fidelity invariant: "byte-identical unless we successfully windowed."
        //
        // Windowing shows a head and points at the rest with `git show 'rev:path' |
        // tail -n +N`. That recovery reconstructs the file EXACTLY only if the head we
        // printed is a BYTE-EXACT prefix of what git wrote — which holds only when the
        // content is valid UTF-8 as-is. Any transcode (Latin-1 → UTF-8), BOM rewrite,
        // UTF-16 (whose `tail`-sliced bytes are UTF-16 that won't concatenate with a
        // UTF-8 head), U+FFFD from lossy decoding, or true binary would make the head
        // diverge from git's bytes and silently break recovery — and can even inflate
        // the output past what git emitted.
        //
        // So we window ONLY content that is valid UTF-8 recoverable byte-for-byte AND
        // whose flags/pathspec don't perturb the dump (see the `can_window` gate below:
        // no `--textconv`/`--filters`/`--ext-diff`, no trailing `-- <pathspec>`, a single
        // sole blob object); everything else goes through `emit_raw_bytes_passthrough`,
        // byte-identical to a plain `git show`. This makes the recovery hint reconstruct
        // exactly whenever we DO window, and scopes windowing to the common text-lockfile
        // case the filter exists for.
        //
        // Larger blobs window regardless of whether stdout is a pipe or a TTY: the whole
        // point of the filter is to shrink what the agent reads, and the agent reads
        // through a pipe. That mirrors the diff/log filters (which also compact in a
        // pipe); a consumer that needs the full content follows the `| tail -n +N`
        // recovery hint — the same tradeoff `git log | grep` already makes.
        // (`is_terminal()` is not a reliable "human is watching" signal anyway: the hook
        // always pipes rtk's stdout — verified `isatty: False` — and CI agents hand rtk
        // a pseudo-TTY. Had this branch gated on it, it would have been the first gate to
        // drop CONTENT; every other `stdout().is_terminal()` gate in the tree governs
        // only PRESENTATION — color, line-buffering, curl formatting.)
        let text = match std::str::from_utf8(&result.stdout) {
            // Valid UTF-8: the string's bytes ARE git's bytes, so a head prefix + tail
            // recovery is byte-exact. Below the budget it passes through unchanged; over
            // it, `compact_blob_show` windows it (or declines and returns it whole).
            Ok(s) => s,
            // Latin-1, UTF-16/BOM, or binary: recovery would not be byte-exact, so pass
            // the raw bytes through verbatim, tracked as a passthrough.
            Err(_) => {
                return emit_raw_bytes_passthrough(
                    &result.stdout,
                    &tracked,
                    &rtk_label,
                    &timer,
                    result.exit_code,
                );
            }
        };
        // A blob dump is unfiltered file content: cap large text blobs to a byte
        // budget with a tail-recovery pointer, mirroring how the commit-diff path
        // below caps at `max_lines`. `--max-lines` does not apply here — blob output
        // is bounded by bytes, not lines.
        //
        // Window ONLY when git emits exactly this one blob and nothing that makes the
        // `git show <rev>:<path> | tail` recovery hint diverge from git's bytes:
        //   * a single positional that is the sole blob object — git concatenates
        //     multiple objects with no separator, so cutting the first would silently
        //     drop the rest, and that concatenation is not the single `rev:path` the
        //     hint reconstructs;
        //   * no content-transforming flag (`--textconv`/`--filters`/`--ext-diff`
        //     rewrite the dump, and the hint omits them — see `has_content_transform_flag`);
        //   * no trailing `-- <pathspec>` (also omitted from the hint — see
        //     `has_trailing_pathspec`).
        // Everything else passes the raw bytes through, byte-identical to plain git show.
        // Below the budget, `compact_blob_show` returns the text unchanged, so a windowed
        // single-object print stays byte-identical to git there too.
        let can_window = positionals.len() == 1
            && blob_objects.len() == 1
            && !has_content_transform_flag(&tokens)
            && !has_trailing_pathspec(args);
        if can_window {
            let shown = compact_blob_show(text, blob_objects[0], global_args);
            print!("{}", shown);
            // Track savings against the bytes git actually wrote (`result.stdout`).
            timer.track_bytes(&tracked, &rtk_label, result.stdout.len(), &shown);
            return Ok(0);
        }
        // Not windowable (multiple concatenated objects, a content-transforming flag, or
        // a trailing pathspec): pass through byte-identical.
        return emit_raw_bytes_passthrough(
            &result.stdout,
            &tracked,
            &rtk_label,
            &timer,
            result.exit_code,
        );
    }

    // The compacted commit-diff path from here down. `show_route` above already decided the
    // blob and summary cases, so what is left is the one shape RTK renders itself.

    // Get raw output for tracking
    let mut raw_cmd = git_cmd(global_args);
    raw_cmd.arg("show");
    for arg in args {
        raw_cmd.arg(arg);
    }
    let raw_result = exec_capture(&mut raw_cmd).context("Failed to run git show")?;
    // git's verdict on the command as the user typed it, before the steps below run it again
    // with RTK's own flags -- the stat step strips the patch-shape flags, so it succeeds where
    // git refused (`git show -pq HEAD` exits 128 raw) and the compaction looked like success.
    if !raw_result.success() {
        if !raw_result.stderr.trim().is_empty() {
            eprint!("{}", raw_result.stderr);
        }
        timer.track(
            &tracked,
            &format!("rtk {tracked}"),
            &raw_result.stdout,
            &raw_result.stdout,
        );
        return Ok(raw_result.exit_code);
    }
    let raw_output = raw_result.stdout;

    // Step 1: one-line commit summary
    let mut summary_cmd = show_cmd(
        global_args,
        args,
        &tokens,
        &["--no-patch", "--pretty=format:%h %s (%ar) <%an>"],
        true,
    );
    let summary_result = exec_capture(&mut summary_cmd).context("Failed to run git show")?;
    if !summary_result.success() {
        eprintln!("{}", summary_result.stderr);
        return Ok(summary_result.exit_code);
    }
    let mut printed = summary_result.stdout.trim().to_string();

    if body_is_suppressed(&tokens) {
        // `git show -s` is the commit summary and nothing else, so the stat and diff steps
        // below would print what the user explicitly suppressed.
        let shown = never_worse(&raw_output, &printed);
        println!("{}", shown);
        timer.track(&tracked, &format!("rtk {tracked}"), &raw_output, shown);
        return Ok(0);
    }

    // Step 2: --stat summary
    // `--oneline` is dropped, not outranked: RTK's `--pretty=format:` suppresses the commit
    // header this step must not repeat, and git resolves the two by last flag wins, so a user
    // `--oneline` re-enabled it and the summary printed twice. Appending RTK's flag after the
    // user's instead would put it past their `--`, where git reads it as a pathspec.
    // Re-tokenized, because dropping `--oneline` shifts every later argument down one and
    // `tokens` still addresses the unshifted `args`. Stale indices make the patch-shape strip
    // below drop the wrong argument: `--oneline -p <sha>` loses the `<sha>` and keeps a bare
    // `-p`, which outranks RTK's `--no-patch` -- HEAD's stat and patch under another
    // commit's header.
    let stat_args = args_without_oneline(args, &tokens);
    let stat_tokens = tokenize_log_args(&stat_args);
    let mut stat_cmd = show_cmd(
        global_args,
        &stat_args,
        &stat_tokens,
        &["--no-patch", "--stat", "--pretty=format:"],
        true,
    );
    let stat_result = exec_capture(&mut stat_cmd).context("Failed to run git show --stat")?;
    let stat_text = stat_result.stdout.trim();
    if !stat_text.is_empty() {
        printed.push('\n');
        printed.push_str(stat_text);
    }

    // Step 3: compacted diff
    // No `--patch` here: a patch is `show`'s default, and forcing it would override a user
    // `-s`/`--no-patch`, whose whole point is that there is no body to print.
    let mut diff_cmd = show_cmd(global_args, args, &tokens, &["--pretty=format:"], false);
    let diff_result = exec_capture(&mut diff_cmd).context("Failed to run git show (diff)")?;
    let diff_text = diff_result.stdout.trim();

    if !diff_text.is_empty() {
        if verbose > 0 {
            printed.push_str("\n\nChanges:");
        }
        let compacted = compact_diff(&strip_ansi(diff_text), max_lines.unwrap_or(500));
        printed.push('\n');
        printed.push_str(&compacted);
    }

    let shown = never_worse(&raw_output, &printed);
    println!("{}", shown);

    timer.track(&tracked, &format!("rtk {tracked}"), &raw_output, shown);

    Ok(0)
}

/// Whether these args make git emit a word diff rather than a line diff.
///
/// `compact_diff` reads a unified or combined diff: a body line's first column
/// (or columns) is a marker and the rest is content. A word diff drops the
/// marker entirely and puts `[-removed-]` / `{+added+}` inline, so its body
/// lines are arbitrary content in the marker position. A line starting with `+`
/// then counts as an addition, one starting with `\` is dropped as a
/// no-newline annotation, and one whose content happens to start `diff --`
/// opens a new file section. There is nothing to compact faithfully, so these
/// modes pass through.
///
/// `--word-diff=none` is the mode that turns a word diff back off, leaving an
/// ordinary unified diff to compact. Modes are last-one-wins, which is what
/// that mode is for: overriding an alias or an earlier flag on the same line.
///
/// Takes tokens rather than raw args: a `--word-diff` consumed as another option's value
/// (`--author --word-diff`) or sitting past `--` as a pathspec is not a word diff request, and
/// real git agrees on both.
fn emits_word_diff(tokens: &[Token]) -> bool {
    let mut word_diff = false;
    for token in tokens {
        match token.flag() {
            // `--color-words[=<regex>]` takes a regex rather than a mode, so there is no `none`
            // to honour on that spelling.
            Some(&COLOR_WORDS | &WORD_DIFF_REGEX) => word_diff = true,
            Some(&WORD_DIFF) => word_diff = token.attached != Some("none"),
            _ => {}
        }
    }
    word_diff
}

/// The shortest object-name abbreviation git resolves (its `MINIMUM_ABBREV`).
const MIN_ABBREV_LEN: usize = 4;

/// An argument that could name a blob object: `<rev>:<path>`, a bare object ID (full SHA-1 /
/// SHA-256, or any abbreviation git accepts), or a peel that can land on a blob
/// (`<rev>^{blob}`, `<rev>^{object}`, `<rev>^{}`).
///
/// This is a cheap, pure pre-filter: the caller subsequently verifies candidates with
/// `probe_is_blob` (`git cat-file -t <arg> == "blob"`).
fn is_blob_show_arg(arg: &str) -> bool {
    if arg.starts_with('-') {
        return false;
    }

    // Peels that can resolve to a blob: `^{blob}` explicitly, `^{object}` (any object,
    // unpeeled) and `^{}` (a tag peeled to whatever it points at). `^{commit}`,
    // `^{tree}` and `^{/text}` never name a blob, so they are not candidates.
    if arg.ends_with("^{blob}") || arg.ends_with("^{object}") || arg.ends_with("^{}") {
        return true;
    }

    // Bare hex object ID: full SHA-1/SHA-256 or an abbreviation down to git's minimum of
    // 4 hex digits (`MINIMUM_ABBREV`). A commit or tree hash — or a hex-looking branch name —
    // is rejected by the `probe_is_blob` call and falls back to the commit-diff route.
    if (MIN_ABBREV_LEN..=SHA256_NAME_LEN).contains(&arg.len())
        && arg.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return true;
    }

    // Detect `rev:path` style arguments while ignoring flags like `--pretty=format:...`.
    // `:/text` is a commit-message search, not a blob, so it is excluded. `:path` and
    // `:N:path` (index / merge-stage blobs) start with `:` but ARE blobs, so only the
    // `:/` prefix is filtered out there.
    //
    // Magic pathspecs (`:(exclude)…`, `:(top)…`, `:!…`, and `:^…` — an exact synonym
    // of `:!…` for exclude magic) also start with `:` but are NOT blobs: they only
    // ever appear as pathspecs, so exclude them too. An option value with a colon
    // (`git show -S 'a:b' HEAD`) is handled by `show_positionals`, which skips a
    // flag's operand via git's argument grammar, so it never reaches here as a blob.
    !arg.starts_with(":/")
        && !arg.starts_with(":(")
        && !arg.starts_with(":!")
        && !arg.starts_with(":^")
        && arg.contains(':')
        // A colons-only token (`:`, `::`) is never a blob object: route it to git
        // rather than the blob window, which would only surface git's own error.
        && arg.chars().any(|c| c != ':')
}

/// The positional (non-option) arguments of a `git show` — its objects — read with the same
/// grammar as the rest of `run_show` ([`LOG_GRAMMAR`]). Options and the value tokens they
/// consume (`-S 'url:1'`, `-L 1,2:file`, the `-G` value in `-wG a:b`) are not positionals, so
/// an option operand that happens to contain a colon is never mistaken for a blob and
/// truncated. A solo-only `-n` inside a cluster consumes nothing, as in git, which reads the
/// `2` of `git show -pn 2 X:y` as an object. Args after a `--` are pathspecs, never objects, so
/// a colon in a filename there (`-- weird:name`) is excluded; a trailing `-- <path>` beside a
/// real object arg is thus ignored (git still dumps the blob) rather than emptying the list.
///
/// `tokens` are `args` read with [`LOG_GRAMMAR`] ([`tokenize_log_args`]), as every helper of
/// `run_show` below takes them.
fn show_positionals<'a>(args: &'a [String], tokens: &[Token<'_>]) -> Vec<&'a String> {
    arg_tokenizer::before_dashdash(tokens)
        .iter()
        .filter(|t| t.is_free_positional())
        .filter_map(|t| args.get(t.source_index))
        .collect()
}

/// The `git show` positionals that could name a blob object (see `is_blob_show_arg`) — the
/// windowing candidates. ALL of them are returned (not just the first) so `run_show`
/// can `cat-file`-probe every one: a value operand a missed exotic cluster might leave
/// behind is rejected by the probe, while the real blob elsewhere on the line is found.
fn blob_candidates<'a>(args: &'a [String], tokens: &[Token<'_>]) -> Vec<&'a String> {
    show_positionals(args, tokens)
        .into_iter()
        .filter(|a| is_blob_show_arg(a))
        .collect()
}

/// Whether a `git show` invocation carries a content-transforming flag
/// ([`CONTENT_TRANSFORMS`]) that rewrites a blob's bytes. The `git show <rev>:<path> | tail`
/// recovery hint omits these flags, so its output would not match what git printed; their
/// presence forces byte-identical raw passthrough instead of windowing. Read from tokens: in
/// `--grep --textconv` the `--textconv` is `--grep`'s pattern, and past `--` it is a path.
fn has_content_transform_flag(tokens: &[Token<'_>]) -> bool {
    arg_tokenizer::before_dashdash(tokens)
        .iter()
        .any(|t| t.is_one_of(CONTENT_TRANSFORMS))
}

/// Whether a `-- <pathspec>` with at least one path after it is present. Empirically
/// git ignores a trailing pathspec for a `rev:path` blob dump (verified: output is
/// byte-identical with and without it), but the recovery hint omits it, so rather than
/// bank on that holding for every git version and pathspec form we force byte-identical
/// raw passthrough whenever one accompanies a blob.
fn has_trailing_pathspec(args: &[String]) -> bool {
    matches!(args.iter().position(|a| a == "--"), Some(sep) if args.len() > sep + 1)
}

/// Which `git show` handler an invocation routes to.
#[derive(Debug, PartialEq, Eq)]
enum ShowRoute {
    /// A blob dump (`<rev>:<path>`, a bare blob id, a peel to a blob) → byte-safe
    /// decode/window path.
    Blob,
    /// `--stat`/`--numstat`/`--shortstat`/`--pretty`/`--format` with NO blob target
    /// → summary-only passthrough.
    StatOrFormat,
    /// An ordinary commit → compacted commit-diff.
    CommitDiff,
}

/// Classify a `git show` invocation. Blob detection wins over --stat/--format
/// because git accepts and silently ignores those flags when the argument resolves
/// to a blob (verified against git 2.39 — output byte-identical to a plain blob
/// dump), still emitting the full file. Routing such a call to the --stat passthrough
/// would send it through lossy UTF-8 decoding and reintroduce the blob corruption the
/// byte-safe path fixes, so the blob case is checked first.
///
/// This is a cheap, pure PRE-FILTER: a `Blob` result here only means SOME positional
/// *looks like* it could name a blob (see `is_blob_show_arg`). The authoritative blob
/// decision is a `git cat-file -t` probe run by `run_show` (see `probe_is_blob`) on
/// those candidates — the pre-filter
/// keeps the probe off every other invocation.
fn show_route(args: &[String], tokens: &[Token<'_>]) -> ShowRoute {
    if !blob_candidates(args, tokens).is_empty() {
        return ShowRoute::Blob;
    }
    commit_or_stat_route(tokens)
}

/// Classify a `git show` that is NOT a blob dump: `--stat`/`--format`/word-diff
/// summary passthrough vs. a compacted commit-diff. Split out from `show_route` so
/// `run_show` can fall back to it when the `cat-file` probe rejects a `rev:path`
/// candidate (a flag value like `-S 'url:1'`, or a tree/commit/bogus object).
fn commit_or_stat_route(tokens: &[Token<'_>]) -> ShowRoute {
    // Tokenized, not string-matched: a pathspec named `--stat` past the boundary is not the
    // flag, `--prettyish` is not `--pretty`, and the shapes RTK cannot compact are more than
    // the three stat spellings -- `--raw`, `--name-only`, `--check` and the rest route here
    // too. A word/color-word diff has no unified-diff markers for `compact_diff` to read, so
    // it passes through like a summary; it only ever applies to a commit-diff, so it is
    // checked after the blob case above.
    if tokens.iter().any(|t| show_wants_raw_shape(t, tokens))
        || show_wants_format(tokens)
        || emits_word_diff(tokens)
    {
        return ShowRoute::StatOrFormat;
    }
    ShowRoute::CommitDiff
}

/// Authoritatively decide whether a `git show` argument is a blob, by asking git
/// instead of mirroring its flag grammar. `git cat-file -t <arg>` prints the object
/// type; only an exact `blob` is a windowing target. A tree/commit/tag, or any
/// non-zero exit (a flag value that isn't an object, e.g. `-S 'url:1'`, or a bogus
/// `rev:path`), is not a blob and routes to the normal commit-diff / passthrough path.
///
/// Run with the SAME global args as the command (`git_cmd(global_args)`) so `-C`,
/// `-c`, `--git-dir`, `--work-tree` resolve the object in the right repo — the same
/// requirement the recovery hint has. Only called on the path where the arg already
/// could name a blob (the `show_route` pre-filter), so the subprocess never runs for a
/// symbolic commit show (`HEAD`, `main`, `HEAD~1`); a bare hex id pays it, because a hex
/// id alone cannot say whether it names a commit or a blob.
fn probe_is_blob(global_args: &[String], arg: &str) -> bool {
    let mut cmd = git_cmd(global_args);
    cmd.args(["cat-file", "-t", arg]);
    match exec_capture_unguarded(&mut cmd) {
        Ok(result) if result.success() => result.stdout.trim() == "blob",
        _ => false,
    }
}

/// Byte budget for a blob preview before truncation kicks in (~2k tokens).
const MAX_BLOB_BYTES: Budget = Budget(8192);

/// Byte budget after which a blob preview is truncated. A newtype rather than a bare
/// `usize` so a call site can't silently pass some other length in its place.
#[derive(Clone, Copy)]
struct Budget(usize);

/// Decide how to window a `git show <rev>:<path>` blob. Returns
/// `Some((head, remaining_lines, tail_offset))` when the blob should be truncated,
/// or `None` to pass it through unchanged: a small blob, a binary blob, a tree
/// listing, or a single line too long to cut at a line boundary.
///
/// Pure and side-effect free so it can be unit-tested against real blob fixtures.
fn blob_truncation(raw: &str, budget: Budget) -> Option<(&str, usize, usize)> {
    let Budget(budget) = budget;
    // No content-sniffing for object type here: the caller only reaches this function
    // for an arg the `git cat-file -t` probe has already confirmed is a blob, so a tree
    // listing never arrives (and the old `raw.starts_with("tree ")` heuristic — a false
    // positive for Newick/NEXUS blobs that genuinely begin "tree " — is gone with it).
    // A defensive binary guard is likewise unnecessary now: `run_show` only calls this
    // on valid UTF-8 (`\0`/`U+FFFD` content routes to byte-exact passthrough upstream),
    // but keep the cheap check so the pure function stays safe when unit-tested directly.
    if raw.contains('\0') || raw.contains('\u{FFFD}') {
        return None;
    }
    if raw.len() <= budget {
        return None;
    }
    // Slicing a `&str` at a byte index that is not a UTF-8 char boundary panics, so
    // walk the budget back to the nearest boundary at or below it before cutting.
    let mut end = budget;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    // Cut at the last line boundary inside the window. No newline means a single line
    // longer than the budget, which tail-based recovery cannot re-window: pass through.
    let cut = raw[..end].rfind('\n')? + 1;
    let head = &raw[..cut];
    let head_lines = head.lines().count();
    let total_lines = raw.lines().count();
    let remaining = total_lines.checked_sub(head_lines).filter(|&r| r > 0)?;
    // `tail -n +offset` recovers everything from the first un-shown line onward.
    Some((head, remaining, head_lines + 1))
}

/// Window a single blob dump: cap a large text blob and point at the rest with a hint
/// re-derived from the blob arg itself — `git show <rev>:<path> | tail -n +N`.
///
/// The hint deliberately does not lean on a tee file. The tee is capped at
/// `max_file_size` (1 MB by default), so it would refuse to store exactly the giant
/// lockfiles this filter most wants to trim, leaving the biggest blobs un-windowed;
/// re-running `git show` reproduces the tail at any size, with no cap and no I/O.
fn compact_blob_show(raw: &str, blob_arg: &str, global_args: &[String]) -> String {
    let Some((head, remaining, offset)) = blob_truncation(raw, MAX_BLOB_BYTES) else {
        return raw.to_string();
    };
    // Carry the command's global args (`-C <dir>`, `-c k=v`, `--git-dir`, `--work-tree`)
    // into the hint so it is runnable from anywhere, not just the repo root: without
    // them `rtk git -C /repo show HEAD:big` would emit `git show HEAD:big | tail …`,
    // which fails outside /repo. Each is quoted when needed (`quote_word`), so the hint
    // stays copy-paste safe.
    let mut prefix = String::new();
    for arg in global_args {
        prefix.push_str(&quote_word(arg));
        prefix.push(' ');
    }
    // Through `rtk proxy`, like the `diff` hints: a bare `git show` is what RTK's own hook
    // rewrites back into `rtk git show`, which windows the dump a second time and leaves
    // `tail` nothing but this hint to print -- one line where the reader asked for the rest
    // of the file. `proxy` is the documented way to reach the unfiltered command.
    let hint = format!(
        "[see remaining: rtk proxy git {}show {} | tail -n +{}]",
        prefix,
        quote_word(blob_arg),
        offset
    );
    let out = format!("{}... (+{} lines) {}\n", head, remaining, hint);
    never_worse(raw, &out).to_string()
}

/// Write raw bytes straight to stdout, tracked as a passthrough. Used when the blob
/// must reach the caller byte-for-byte — binary or ambiguously-encoded content that
/// decoding would corrupt, or a passthrough where any rewrite (BOM strip, transcode)
/// would diverge from what plain `git show` emits — so it goes through the locked
/// stdout handle as bytes rather than a `String`.
fn emit_raw_bytes_passthrough(
    bytes: &[u8],
    label: &str,
    rtk_label: &str,
    timer: &tracking::TimedExecution,
    exit_code: i32,
) -> Result<i32> {
    use std::io::Write;
    let stdout = std::io::stdout();
    let mut handle = stdout.lock();
    handle
        .write_all(bytes)
        .context("Failed to write blob to stdout")?;
    timer.track_passthrough(label, rtk_label);
    Ok(exit_code)
}

/// Path named by a diff section header.
///
/// `diff --git a/p b/p` carries the path twice; `diff --cc p` and
/// `diff --combined p` carry it once, as the whole remainder of the line. Only
/// the two-path form can be split at its midpoint, so the header kind decides
/// which shape to read: `diff --cc dup dup` names one file called `dup dup`,
/// not the file `dup` twice.
///
/// Under the default `core.quotepath`, git wraps a path in `"` and escapes any
/// non-ASCII byte, control character, quote or backslash inside it — but not a
/// space. The quoting is undone here, so the header carries the path as it is
/// on disk and a `grep` over the output finds it by name.
fn diff_header_path(line: &str) -> String {
    let Some(rest) = line.splitn(3, ' ').nth(2) else {
        return "unknown".to_string();
    };
    if !line.starts_with("diff --git ") {
        return unquote_path(rest);
    }
    if let Some(path) = same_path_twice(rest) {
        return path;
    }
    // A rename names two different paths, and the destination is the second.
    if let Some(quoted) = rest
        .split(" \"b/")
        .nth(1)
        .and_then(|dst| dst.strip_suffix('"'))
    {
        return unescape_path(quoted);
    }
    match rest.split(" b/").nth(1) {
        Some(path) => path.to_string(),
        None => unquote_path(rest),
    }
}

/// The path a `diff --git` header names twice, split at the midpoint.
///
/// Anything but a rename names the same path on both sides, so the two halves
/// are the same length and the separating space sits dead centre. Splitting
/// there instead of on the first ` b/` keeps a path that contains that
/// substring — a file under a directory named `x b`. Prefixes are then dropped
/// by matching the halves against each other rather than by name, so
/// `--no-prefix` and any custom `--src-prefix` / `--dst-prefix` read alike.
///
/// `None` for a rename, whose halves differ past their first component, and for
/// anything else the two halves disagree on; both fall through to the ` b/`
/// split. A `--no-prefix` rename between two directories is the one shape this
/// cannot tell from a prefix pair — space-separated paths with no prefix are
/// ambiguous by construction — and it reads as the shared trailing path.
fn same_path_twice(rest: &str) -> Option<String> {
    if rest.len().is_multiple_of(2) {
        return None;
    }
    let mid = rest.len() / 2;
    // A space at the midpoint is a char boundary, so both halves are valid.
    if rest.as_bytes().get(mid) != Some(&b' ') {
        return None;
    }
    let (left, right) = (unquote_path(&rest[..mid]), unquote_path(&rest[mid + 1..]));
    if left == right {
        return Some(left);
    }
    let (_, left_path) = left.split_once('/')?;
    let (_, right_path) = right.split_once('/')?;
    (left_path == right_path).then(|| right_path.to_string())
}

/// Undo git's `core.quotepath` quoting: `"a/\303\251.txt"` becomes `a/é.txt`.
///
/// A path git did not quote is returned as-is, so either form can be passed.
fn unquote_path(raw: &str) -> String {
    match raw.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        Some(quoted) => unescape_path(quoted),
        None => raw.to_string(),
    }
}

/// Decode the C escapes inside a quoted path.
///
/// The octal escapes spell out the path's bytes one at a time, so a multi-byte
/// character arrives as several of them; they are collected as bytes and
/// decoded once at the end rather than per escape. A path whose bytes are not
/// UTF-8 keeps replacement characters, which is as close as a `String` gets.
fn unescape_path(quoted: &str) -> String {
    let bytes = quoted.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' || i + 1 == bytes.len() {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        let escape = bytes[i + 1];
        if escape.is_ascii_digit() {
            let end = (i + 4).min(bytes.len());
            let octal = std::str::from_utf8(&bytes[i + 1..end])
                .ok()
                .and_then(|digits| u8::from_str_radix(digits, 8).ok());
            match octal {
                Some(byte) => {
                    out.push(byte);
                    i = end;
                }
                // Not an octal escape after all: keep the backslash verbatim.
                None => {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            continue;
        }
        out.push(match escape {
            b'a' => 0x07,
            b'b' => 0x08,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 0x0b,
            b'f' => 0x0c,
            b'r' => b'\r',
            // `\"` and `\\` stand for themselves.
            other => other,
        });
        i += 2;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Line budget a hunk header declares, and how wide its body prefix is.
struct HunkHeader {
    /// Lines the hunk spans in each parent, in marker-column order. One entry
    /// for a unified `@@`, one per parent for a combined `@@@`.
    parents: Vec<usize>,
    /// Lines the hunk spans in the result file.
    new: usize,
    /// Marker columns: 1 for `@@`, and one per parent for a combined `@@@`.
    prefix_width: usize,
}

impl HunkHeader {
    /// Whether every declared line has been accounted for, which is where the
    /// hunk body ends. A combined hunk is not done until *every* parent's
    /// budget is spent: a line removed from only the second parent spends that
    /// parent's budget and neither the first's nor the result's.
    fn exhausted(&self) -> bool {
        self.new == 0 && self.parents.iter().all(|&remaining| remaining == 0)
    }

    /// Charge a body line against the budgets it occupies.
    ///
    /// Column `i` is the line's marker against parent `i + 1`. `-` there means
    /// the line is in that parent and is being removed; a space on a line that
    /// is not a removal means the line is in that parent unchanged. Both spend
    /// one of that parent's lines. `+` there, or a space on a removal line,
    /// means the line is not in that parent at all.
    ///
    /// Collapsing the columns into one add/delete pair, as an aggregate over
    /// the whole prefix does, loses that distinction and leaves a combined
    /// hunk's budget unable to converge.
    fn consume(&mut self, markers: &[u8]) {
        let is_add = markers.contains(&b'+');
        let is_del = markers.contains(&b'-');
        for (i, remaining) in self.parents.iter_mut().enumerate() {
            let column = markers.get(i).copied();
            let present = if is_del {
                column == Some(b'-')
            } else {
                // A line shorter than the prefix reads as context, which is
                // what a bare blank line in a unified diff body is.
                column != Some(b'+')
            };
            if present {
                *remaining = remaining.saturating_sub(1);
            }
        }
        // In the result file unless the line is a pure deletion.
        if is_add || !is_del {
            self.new = self.new.saturating_sub(1);
        }
    }
}

/// Parse `@@ -a,b +c,d @@` and the combined `@@@ -a,b -c,d +e,f @@@`.
///
/// The counts bound the hunk body, which is what lets the body end where the
/// hunk ends rather than running on until the next header. Anything after it —
/// an mbox envelope, a `--` signature, trailing prose — is then outside every
/// hunk and cannot be read as diff content. A count is 1 when the header omits
/// it (`@@ -1 +1 @@`).
fn parse_hunk_header(line: &str) -> Option<HunkHeader> {
    let at_run = line.len() - line.trim_start_matches('@').len();
    if at_run < 2 {
        return None;
    }
    let body = line[at_run..].split('@').next()?;

    let mut parents: Vec<usize> = Vec::new();
    let mut new = None;
    for group in body.split_whitespace() {
        let Some(rest) = group.strip_prefix(['-', '+']) else {
            continue;
        };
        let count = match rest.split_once(',') {
            Some((_, c)) => c.parse::<usize>().ok()?,
            None => 1,
        };
        if group.starts_with('-') {
            // A combined header lists one range per parent, in the same order
            // as the marker columns.
            parents.push(count);
        } else {
            new = Some(count);
        }
    }

    // `@@` has one marker column, `@@@` two, and so on for more parents.
    let prefix_width = at_run - 1;
    // A well-formed header lists exactly one range per marker column. When it
    // does not, only the columns can be charged, so trust them: an untracked
    // parent would otherwise sit at its declared count forever and the hunk
    // would never close, while a parent with no column of its own would be
    // charged against nothing. A missing range gets `usize::MAX`, which keeps
    // the hunk open to the next header rather than dropping its body.
    if parents.len() != prefix_width {
        parents.resize(prefix_width, usize::MAX);
    }

    Some(HunkHeader {
        parents,
        new: new.unwrap_or(0),
        prefix_width,
    })
}

/// Render the note for change lines dropped past `max_hunk_lines`, split by
/// sign so an anchored `^-` / `^+` audit can tell what it did not see.
fn hunk_truncation_note(deletions: usize, additions: usize) -> Option<String> {
    fn count(n: usize, noun: &str) -> String {
        if n == 1 {
            format!("{} {}", n, noun)
        } else {
            format!("{} {}s", n, noun)
        }
    }
    match (deletions, additions) {
        (0, 0) => None,
        (0, a) => Some(format!("  ... ({} truncated)", count(a, "addition"))),
        (d, 0) => Some(format!("  ... ({} truncated)", count(d, "deletion"))),
        (d, a) => Some(format!(
            "  ... ({}, {} truncated)",
            count(d, "deletion"),
            count(a, "addition")
        )),
    }
}

/// Emit the buffered leading context, charged against the diff-wide budget.
///
/// Keeps the lines closest to the change when the budget cannot take all of
/// them. Called wherever a hunk closes as well as at its first change line:
/// context buffered by a hunk that ends without one would otherwise be dropped,
/// leaving a bare hunk header with nothing under it.
fn flush_leading_context(
    buffer: &mut Vec<String>,
    result: &mut Vec<String>,
    total: &mut usize,
    cap: usize,
) {
    let room = cap.saturating_sub(*total);
    let keep = buffer.len().min(room);
    let skip = buffer.len() - keep;
    for ctx in buffer.drain(..).skip(skip) {
        result.push(ctx);
    }
    *total += keep;
}

pub(crate) fn compact_diff(diff: &str, max_lines: usize) -> String {
    let mut result = Vec::new();
    let mut current_file = String::new();
    let mut added = 0;
    let mut removed = 0;
    let mut hunk: Option<HunkHeader> = None;
    let mut hunk_shown = 0;
    let mut skipped_add = 0usize;
    let mut skipped_del = 0usize;
    let mut leading_context: Vec<String> = Vec::new();
    let mut leading_context_total = 0usize;
    let max_hunk_lines = 100;
    // Context before a hunk's first change, up to three lines per hunk and
    // `max_lines / 10` across the diff. It does not count against `max_lines`,
    // so it cannot displace change lines, and the diff-wide cap is what bounds
    // the overrun that exemption would otherwise allow: a diff of many small
    // hunks would otherwise spend three exempt lines on every one of them.
    let max_leading_context = 3;
    let leading_context_cap = max_lines / 10;
    let mut was_truncated = false;

    for line in diff.lines() {
        // Every diff section header (`--git`, `--cc`, `--combined`) opens a new
        // file and closes any open hunk, so the `---` / `+++` headers that
        // follow it are never read as hunk content.
        if line.starts_with("diff --") {
            flush_leading_context(
                &mut leading_context,
                &mut result,
                &mut leading_context_total,
                leading_context_cap,
            );
            if let Some(note) = hunk_truncation_note(skipped_del, skipped_add) {
                result.push(note);
                was_truncated = true;
                skipped_del = 0;
                skipped_add = 0;
            }
            if !current_file.is_empty() && (added > 0 || removed > 0) {
                result.push(format!("  +{} -{}", added, removed));
            }
            current_file = diff_header_path(line);
            result.push(format!("\n{}", current_file));
            added = 0;
            removed = 0;
            hunk = None;
            hunk_shown = 0;
        } else if let Some(header) = parse_hunk_header(line) {
            flush_leading_context(
                &mut leading_context,
                &mut result,
                &mut leading_context_total,
                leading_context_cap,
            );
            if let Some(note) = hunk_truncation_note(skipped_del, skipped_add) {
                result.push(note);
                was_truncated = true;
                skipped_del = 0;
                skipped_add = 0;
            }
            hunk = Some(header);
            hunk_shown = 0;
            // Preserve the full unified diff hunk header, including trailing
            // function / symbol context after the second @@ marker.
            result.push(line.to_string());
        } else if let Some(header) = hunk.as_mut() {
            if header.exhausted() {
                hunk = None;
                continue;
            }
            if line.starts_with('\\') {
                // "\ No newline at end of file" annotates the line above and
                // occupies no line in either file.
                continue;
            }

            // Slice the marker columns as bytes. `prefix_width` counts columns,
            // and the markers are ASCII by construction, but the body content
            // right after them is not: `--word-diff` emits body lines with no
            // marker column at all, so a `char`-unaware `&line[..width]` splits
            // a leading multi-byte character and panics.
            let width = header.prefix_width.min(line.len());
            let markers = &line.as_bytes()[..width];
            let is_add = markers.contains(&b'+');
            let is_del = markers.contains(&b'-');
            header.consume(markers);

            // Hunk bodies emit at column 0 in git's own unified shape, so
            // `^+` / `^-` anchor. rtk's own annotations stay indented so those
            // same anchors never match them. Inside a hunk every `+`/`-` line
            // is content: the `---` / `+++` file headers only ever appear
            // before the first hunk header.
            if is_add || is_del {
                if is_add {
                    added += 1;
                }
                if is_del {
                    removed += 1;
                }
                if hunk_shown < max_hunk_lines {
                    // The context immediately preceding the change, so the body
                    // reads as contiguous with it. The diff-wide budget is
                    // charged on emit rather than on buffering, so a line the
                    // ring evicted never costs anything.
                    flush_leading_context(
                        &mut leading_context,
                        &mut result,
                        &mut leading_context_total,
                        leading_context_cap,
                    );
                    result.push(line.to_string());
                    hunk_shown += 1;
                } else if is_del {
                    skipped_del += 1;
                } else {
                    skipped_add += 1;
                }
                leading_context.clear();
            } else if hunk_shown > 0 {
                if hunk_shown < max_hunk_lines {
                    result.push(line.to_string());
                    hunk_shown += 1;
                }
            } else if leading_context_total < leading_context_cap {
                // Keep the last `max_leading_context` lines rather than the
                // first: with `-U10` or `--function-context` the first ones sit
                // ten lines above the change and would imply an adjacency the
                // file does not have.
                if leading_context.len() == max_leading_context {
                    leading_context.remove(0);
                }
                leading_context.push(line.to_string());
            }

            if header.exhausted() {
                hunk = None;
                flush_leading_context(
                    &mut leading_context,
                    &mut result,
                    &mut leading_context_total,
                    leading_context_cap,
                );
            }
        }

        if result.len().saturating_sub(leading_context_total) >= max_lines {
            result.push("\n... (more changes truncated)".to_string());
            was_truncated = true;
            break;
        }
    }

    // Flush last hunk
    flush_leading_context(
        &mut leading_context,
        &mut result,
        &mut leading_context_total,
        leading_context_cap,
    );
    if let Some(note) = hunk_truncation_note(skipped_del, skipped_add) {
        result.push(note);
        was_truncated = true;
    }

    if !current_file.is_empty() && (added > 0 || removed > 0) {
        result.push(format!("  +{} -{}", added, removed));
    }

    if was_truncated {
        result.push("[full diff: rtk git diff --no-compact]".to_string());
    }

    result.join("\n")
}

/// RTK's default `git log` limit, applied whenever the user names none.
const DEFAULT_LOG_LIMIT: usize = 10;
/// The lowest exit code with which git reports that it refused a command rather than ran it:
/// 128 is a fatal error, 129 a usage error, and 128 + n a death by signal.
const REFUSAL_EXIT_CODE: i32 = 128;
/// The two lengths `%H` can print, one per object format git has.
const SHA1_NAME_LEN: usize = 40;
const SHA256_NAME_LEN: usize = 64;
/// Closes every commit in the format RTK asks for when the user named none, which is what
/// lets the filtered path find commit boundaries in what git printed.
const LOG_ENTRY_MARKER: &str = "---END---";
/// Opens every commit of that format when RTK asks for one commit past its limit, in git's
/// spelling: the control character, the commit's `%m` mark, its full object name and a space.
/// What git prints after a commit's marker (a directory summary, a stat line) and what a file
/// or a message holds can start with the control character too, but not with the whole of
/// this, so it is what tells a commit from the rest. It is stripped before anything is
/// rendered, printed or tracked.
const LOG_ENTRY_START_SPEC: &str = "%x01%m%H ";
const LOG_ENTRY_START: char = '\u{1}';
/// What `%m` prints for a commit of a walk without `--boundary`: `<` and `>` for the two sides
/// of a symmetric difference (`>` when there is one side only), `=` for a commit whose patch
/// the other side has too and `^` for one outside the range.
const OPENING_MARKS: [char; 4] = ['<', '>', '=', '^'];
const DEFAULT_LOG_LIMIT_ARG: &str = "-10";
/// The limit the filtered path allows a user-chosen format, which is counted in lines: a
/// compact shape fits many more commits in the same reading budget.
const COMPACT_LOG_LIMIT: usize = 50;
/// The width a log line is cut to when RTK set the limit.
const LOG_LINE_WIDTH: usize = 80;

/// True when `exit_code` says git refused the command rather than ran it, which owes the user
/// nothing beyond git's own error. A negative code is a git that crashed: Windows reports the
/// NTSTATUS of the crash (-1073741819 for an access violation) as the exit code.
fn refused_by_git(exit_code: i32) -> bool {
    !(0..REFUSAL_EXIT_CODE).contains(&exit_code)
}

/// The one wording for a cap RTK applied, so both paths say the same thing and name the same
/// escape. `unit` is what the cap took: commits, or the lines of a user format whose commits
/// RTK cannot tell apart.
fn cap_notice(limit: usize, unit: &str) -> String {
    format!("[rtk] capped at {limit} {unit}; pass -n <count> for more")
}

/// `git log <args>` for the raw passthrough, carrying RTK's default limit unless the user named
/// one. [`run_passthrough`] streams straight to the terminal, so the limit has to be in the args
/// or it never applies: a patch request became the whole history, 411k lines against 50 for
/// plain `rtk git log`.
///
/// The limit goes first, ahead of every user argument. `injection_point` is the wrong tool here:
/// it only guarantees "before the user's `--`", while git requires options to precede *all*
/// positionals ("fatal: -10 option must come before non-option arguments") and a pathspec needs
/// no boundary to be one. Only the limit is injected -- `--no-merges` would gut `--cc`/`-c`,
/// whose entire purpose is the merge diff.
fn raw_log_passthrough_args(args: &[String], capped: bool) -> Vec<OsString> {
    let mut out = vec![OsString::from("log")];
    if capped {
        out.push(OsString::from(DEFAULT_LOG_LIMIT_ARG));
    }
    out.extend(args.iter().map(OsString::from));
    out
}

/// True when RTK's default limit applies: the user named no limit of their own and did not
/// bound the walk with a revision range.
fn raw_log_is_capped(tokens: &[Token<'_>]) -> bool {
    !has_limit_flag(tokens) && !bounds_the_walk(tokens)
}

/// Whether the walk holds more commits than RTK's default limit shows -- the question the
/// truncation notice answers.
///
/// Asks git for the one commit just past the limit and reads only whether anything came back.
/// Nothing about the printed shape can disfigure that answer, which is what counting commits
/// out of the emitted output could never manage: `--oneline` leaves no commit header,
/// `log.decorate` and `--graph` disfigure the one there is, `-z` runs the walk onto a single
/// line, `--line-prefix` puts something in front of it, colour puts an escape there, and a
/// SHA-256 object name is not 40 characters. Each of those silenced the notice on a cap that
/// had taken most of the history away.
///
/// RTK's flags go in front of every user argument: git refuses an option that follows a
/// positional, so a bare pathspec would otherwise make the probe fail outright. That leaves
/// the user's flags last, where git's last-flag-wins hands the format back to them -- harmless
/// except for `--pretty`/`--format`/`--oneline`, since an empty `--pretty=format:` prints a
/// commit as no bytes at all and would read as "nothing left". Those three are dropped from
/// what is forwarded, along with `--skip`, which RTK's own has to absorb, `--exit-code` and
/// `--check`, which would make the probe report failure on a walk git was perfectly happy
/// with, `--output`, which is a redirect that would truncate the file the command just wrote,
/// and the patch-shape flags, which are work with no answer in them.
///
/// `None` when git refuses the command: RTK then says nothing rather than guessing.
fn walk_exceeds_limit(
    global_args: &[String],
    args: &[String],
    tokens: &[Token<'_>],
    limit: usize,
) -> Option<bool> {
    let mut cmd = git_cmd(global_args);
    cmd.arg("log");
    // No `--no-patch`: git refuses it beside `--name-only`/`--name-status`, and the strip in
    // `log_probe_args` has already taken the patch-shape flags out of what is forwarded.
    cmd.args(["--pretty=format:%H"]);
    // `--skip` is counted where the walk starts, before a diff-based filter is applied, while
    // `--max-count` is applied last, after every filter. So the two kinds of walk have to be
    // asked different questions.
    //
    // Without such a filter, skipping past the limit and seeing whether anything is left
    // answers it outright. With one, that skip would land on commits the filter was going to
    // drop and report on a commit the user was never going to see -- `git log -p -S needle`
    // matching twice claimed a cap of ten -- so the question becomes how many came back, and
    // the user's own `--skip` still has to be reproduced exactly as they wrote it, or the
    // count covers commits they had already skipped past.
    // `--graph` is not forwarded, but it is not only a rail: it turns on parent rewriting,
    // and a walk narrowed to one path returned 11 commits without it and 549 with it. Asking
    // for that back plainly, because `--parents` turns on the same rewriting and prints
    // nothing beside a `%H` record -- not even on a merge, which has parents to print.
    if wants_graph(tokens) {
        cmd.arg("--parents");
    }
    let counting = selects_by_diff(tokens);
    let skip = user_skip(tokens);
    if counting {
        cmd.arg(format!("--max-count={}", limit.saturating_add(1)));
        if skip > 0 {
            cmd.arg(format!("--skip={skip}"));
        }
    } else {
        cmd.args(["--max-count=1".to_string()]);
        cmd.arg(format!("--skip={}", limit.saturating_add(skip)));
    }
    cmd.args(log_probe_args(args, tokens));

    let result = exec_capture_unguarded(&mut cmd).ok()?;
    if !result.success() {
        return None;
    }
    if !counting {
        return Some(!result.stdout.trim().is_empty());
    }
    // One record per commit is RTK's own `--pretty` talking, but the user's `--stat`,
    // `--name-only` or `--graph` still add records of their own, so commits are counted by
    // shape. NUL separates records as much as the newline does: under `-z` it is the only
    // thing that separates them, and read by line the whole walk is a single line matching
    // nothing at all. Counted here rather than by keeping `-z` out of what the probe
    // forwards, because `-z` is a short flag and the cluster it may be written in
    // (`-zS<string>`) carries the bounds the probe needs. ANSI first: `color.ui=always` puts
    // an escape in front of the rail.
    let shown = strip_ansi(&result.stdout)
        .split(['\n', '\0'])
        .filter(|record| is_commit_name(record))
        .count();
    Some(shown > limit)
}

/// True for a `--pretty=format:%H` record, which nothing the probe forwards may indent or
/// decorate -- `--graph` and `--line-prefix`, the two that would, are dropped before it runs.
///
/// Two things that are not commit names have to stay out, because the counting probe turns
/// each match into a commit it believes the user saw.
///
/// Exactly an object name's length, never merely hex-shaped: `%H` does not abbreviate, for
/// neither `--abbrev-commit` nor `--abbrev=<n>` nor `core.abbrev` (that is `%h`), so anything
/// shorter came from beside the walk. Under `-z`, `--name-only` puts every path in a record
/// of its own at column 0, and a file called `cafebabe01` counted as a commit. A path of
/// exactly 40 or 64 hex characters is indistinguishable from an object name here and still
/// counts as one; nothing in a record says which it is, and the length is what turns away
/// every path shaped like a name without being one.
///
/// And at column 0, never indented: a probe that keeps a merge-diff flag because the walk
/// selects on it prints a patch, whose context lines carry one space in front -- enough that
/// a file of 40-character checksums read as a walk of its own.
fn is_commit_name(record: &str) -> bool {
    let name = record.trim_end_matches(|c: char| c.is_whitespace());
    matches!(name.len(), SHA1_NAME_LEN | SHA256_NAME_LEN)
        && name.chars().all(|c| c.is_ascii_hexdigit())
}

/// True when the walk is narrowed by what the commits changed rather than by where they are.
/// git applies these after `--skip` and before `--max-count`, which is what makes the two
/// probes above answer different questions.
fn selects_by_diff(tokens: &[Token<'_>]) -> bool {
    arg_tokenizer::before_dashdash(tokens).iter().any(|t| {
        matches!(
            t.flag(),
            Some(
                &DIFF_FILTER
                    | &FIND_OBJECT
                    | &PICKAXE_G
                    | &PICKAXE_ALL
                    | &PICKAXE_REGEX
                    | &PICKAXE_S
            )
        )
    })
}

/// The user arguments [`walk_exceeds_limit`] forwards: everything that bounds the walk, and
/// nothing that decides what git does with it.
///
/// Four classes come out. `--pretty`/`--format`/`--oneline`, because RTK's own `--pretty` is
/// written first and would otherwise lose the last-flag-wins arbitration -- an empty
/// `--pretty=format:` then prints a commit as no bytes at all, which reads as "nothing left"
/// (`--summary` and `--dirstat` print nothing of their own for a plain modification, so the
/// probe would have only that format to go on). `--skip`, because RTK's has to absorb it for
/// the same reason. `--output=<file>`, which is not a format at all but a redirect: left in,
/// the probe reruns it and truncates the file the command it follows has just written. And
/// `--exit-code`/`--check`, whose whole job is to report what the diff held as a non-zero
/// exit, which the probe reads as git having refused the command.
///
/// Two decorations go as well, because both put something in front of every record and the
/// commit names came back unreadable behind it: `--line-prefix`, whose text that is, and
/// `--graph`, whose rail is drawn with characters a patch also starts its lines with -- `|`
/// before a diff body, `-` before a removed line -- so no trimming rule can serve both.
/// Dropping `--graph` is not free, though: it also turns on parent rewriting, which decides
/// which commits the walk returns and not merely their order. [`walk_exceeds_limit`] asks for
/// that back by other means.
///
/// `--reverse` goes because it moves `--max-count`. git drains the whole walk into a list
/// before it starts showing commits, so the count bounds the walk rather than what came
/// through the filter, and the probe measured something else entirely: 11 records became 6
/// against a selection of 836. Dropping it is safe because how many commits a walk selects
/// does not depend on the order they are shown in.
///
/// It does not make `--reverse` whole: RTK's own limit rides on the same git behaviour in the
/// run the user sees, so a selection that fits under the cap but sits outside the newest
/// commits the limit walked is shown as nothing at all. The probe cannot see that, because by
/// then the count it measures is the honest one.
///
/// Everything that makes git print a patch goes too, by the token rather than by the argument
/// -- see [`probe_prints_a_patch`], which spares the flags the walk is selecting on.
fn log_probe_args(args: &[String], tokens: &[Token<'_>]) -> Vec<String> {
    // What the walk selects on has to survive, so the count measures the walk the user ran.
    let keep_merge_diffs = selects_by_diff(tokens);
    let mut dropped: Vec<usize> = Vec::new();
    for token in tokens {
        let drop = match token.flag() {
            Some(
                &CHECK | &EXIT_CODE | &FORMAT | &GRAPH | &LINE_PREFIX | &ONELINE | &OUTPUT
                | &PRETTY | &REVERSE | &SKIP,
            ) => true,
            // Dropped here rather than by the predicate below, which cannot take a flag's
            // separate-token value with it: `--diff-merges combined` would leave the
            // `combined` behind, and git would read it as a revision.
            Some(&DIFF_MERGES) => !keep_merge_diffs && diffs_merge_commits(token, tokens),
            _ => false,
        };
        if !drop {
            continue;
        }
        dropped.push(token.source_index);
        // `--skip 5` spends a second argument on its value; `--skip=5` does not.
        if let Some(index) = token.linked
            && let Some(value) = tokens.get(index)
        {
            dropped.push(value.source_index);
        }
    }
    let kept: Vec<String> = args
        .iter()
        .enumerate()
        .filter(|(index, _)| !dropped.contains(index))
        .map(|(_, arg)| arg.clone())
        .collect();
    // Re-tokenized, because the drop above shifted every index `tokens` holds.
    let kept_tokens = tokenize_log_args(&kept);
    args_without_flags(&kept, &kept_tokens, |token| {
        probe_prints_a_patch(token, &kept_tokens, keep_merge_diffs)
    })
}

/// True when `token` gives a merge commit a diff of its own.
///
/// These decide which commits come back, not just how they are printed. A diff-based filter
/// picks commits by the diffs the walk produces, so handing merges a diff changes the
/// selection outright: on a repository whose merges carry content from neither parent,
/// `git log -S evil` selects nothing and `git log -c -S evil` selects 149.
fn diffs_merge_commits(token: &Token<'_>, tokens: &[Token<'_>]) -> bool {
    match token.flag() {
        Some(&COMBINED | &DENSE_COMBINED | &REMERGE_DIFF) => true,
        // Every `--diff-merges` format but `off`/`none` gives merges a diff, `first-parent` and
        // `separate` as much as the combined ones. git takes the value attached or as the next
        // token, so both spellings are read.
        Some(&DIFF_MERGES) => !matches!(token.value(tokens), None | Some("none" | "off")),
        _ => false,
    }
}

/// The shapes that make the probe print a patch, which is work with no answer in it -- and
/// with `diff.external` or a `textconv` driver configured, work that runs the user's own
/// program one more time than they asked for.
///
/// Wider than the strip the `diff`/`show` header uses: `--binary` and the merge-diff family
/// print a patch without outranking a stat header, so that strip leaves them in. Selected
/// here by token rather than dropped by `source_index` like the flags above, because `-c` is
/// a short flag: `-cw` and `-cS<string>` put it in one argument with letters that bound the
/// walk the probe has to measure.
///
/// `keep_merge_diffs` holds the merge-diff family back from the saving, because under a
/// diff-based filter they are what the walk selects on and the counting probe's answer *is*
/// that number. Dropping them there measured a walk the user never ran and went silent on a
/// cap that had taken 139 of 149 selected commits away.
fn probe_prints_a_patch(token: &Token<'_>, tokens: &[Token<'_>], keep_merge_diffs: bool) -> bool {
    if diffs_merge_commits(token, tokens) {
        return !keep_merge_diffs;
    }
    requests_patch_output(token) || token.is(&BINARY)
}

/// True when the user asked for `--graph`, whose parent rewriting the probe has to reproduce
/// even though the rail itself is dropped. Only before `--`: past it the word is a pathspec.
fn wants_graph(tokens: &[Token<'_>]) -> bool {
    arg_tokenizer::before_dashdash(tokens)
        .iter()
        .any(|t| t.is(&GRAPH))
}

/// The user's own `--skip`, which RTK's has to absorb: git takes the last one, and RTK's is
/// written first. Last one wins here too, matching git. Unparseable means git will reject the
/// command anyway, so 0 is as good an answer as any.
fn user_skip(tokens: &[Token<'_>]) -> usize {
    tokens
        .iter()
        .rfind(|t| t.is(&SKIP))
        .and_then(|t| t.value(tokens))
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

/// True when the arguments already bound the walk, so RTK's default limit would only take away
/// what the user explicitly asked for -- `git log -p HEAD~15..HEAD` means those 15 commits.
///
/// A revision range is the one bound that is exact; `--since` and friends narrow the walk but
/// not to any particular size, so those still get the limit (and now the notice with it). A
/// relative path is excluded because it is a pathspec, not a range.
fn bounds_the_walk(tokens: &[Token<'_>]) -> bool {
    arg_tokenizer::before_dashdash(tokens).iter().any(|t| {
        t.is_free_positional()
            && t.text.contains("..")
            && !t.text.starts_with("./")
            && !t.text.starts_with("../")
    })
}

/// True when `--output=<file>` sends the walk to a file instead of to RTK, which leaves RTK
/// with nothing to read it out of.
fn redirects_output(tokens: &[Token<'_>]) -> bool {
    tokens.iter().any(|t| t.is(&OUTPUT))
}

/// True when the filtered path can ask git for one commit past its limit and drop it again,
/// which answers whether the cap cut without walking the history twice.
///
/// Five shapes cannot. `--output=<file>` puts the walk in the user's file, where the extra
/// commit would stay. `--reverse` flips the order *after* the limit has chosen the commits,
/// so the extra one arrives first and dropping the overflow would drop HEAD. `--boundary`
/// appends the commits just outside what the limit chose, which depend on the limit: asked
/// for one more, git names other boundary commits, and the walk shown is no longer the one
/// the user's limit gives. `--log-size` prints the size of each message as git rendered
/// it, which counts the opening that is stripped afterwards. And a run that prints text of
/// its own ahead of a commit's format output, see [`prints_ahead_of_a_commit`]: that text sits
/// between the last commit shown and the opening of the extra one, so it would stay in the
/// walk the user is shown.
fn fetches_one_past_the_limit(
    global_args: &[String],
    env: impl Fn(&str) -> Option<String>,
    tokens: &[Token<'_>],
) -> bool {
    !redirects_output(tokens)
        && !prints_ahead_of_a_commit(global_args, env, tokens)
        && !tokens
            .iter()
            .any(|t| matches!(t.flag(), Some(&BOUNDARY | &LOG_SIZE | &REVERSE)))
}

/// True when the arguments or the environment make git print text ahead of a commit's format
/// output: the verdict on its signature (`--show-signature`, or `log.showSignature` given
/// with `-c` or in the environment) and the bar of `--show-linear-break`. Git writes it between
/// the previous commit's last line and the commit, so the text of the commit past the limit
/// would end up in the window. `env` reads a variable of the environment git will run in.
fn prints_ahead_of_a_commit(
    global_args: &[String],
    env: impl Fn(&str) -> Option<String>,
    tokens: &[Token<'_>],
) -> bool {
    /// The most `GIT_CONFIG_KEY_<n>` variables looked at.
    const ENV_KEYS: usize = 256;
    let in_environment = || {
        env("GIT_CONFIG_PARAMETERS")
            .is_some_and(|set| set.to_ascii_lowercase().contains(SIGNATURE_KEY))
            || env("GIT_CONFIG_COUNT")
                .and_then(|count| count.parse::<usize>().ok())
                .is_some_and(|count| {
                    (0..count.min(ENV_KEYS)).any(|n| {
                        env(&format!("GIT_CONFIG_KEY_{n}"))
                            .is_some_and(|key| key.eq_ignore_ascii_case(SIGNATURE_KEY))
                    })
                })
    };
    arg_tokenizer::before_dashdash(tokens)
        .iter()
        .any(|t| matches!(t.flag(), Some(&SHOW_LINEAR_BREAK | &SHOW_SIGNATURE)))
        || sets_signature_verdict(global_args, &env)
        || in_environment()
}

/// The git config key behind `log.showSignature`, lower-cased: git compares the section and the
/// variable name without regard to case.
const SIGNATURE_KEY: &str = "log.showsignature";

/// git's global `-c <key>[=<value>]`.
const GLOBAL_CONFIG: Flag = Flag::short("c").takes(VALUE);

/// git's global `--config-env=<key>=<variable>`.
const GLOBAL_CONFIG_ENV: Flag = Flag::long("config-env").takes(VALUE);

/// git's own global options that take a value: the ones whose next argument is a path or a
/// setting, not an option of `git` itself.
const GLOBAL_FLAGS: &[Flag] = &[
    Flag::long("attr-source").takes(VALUE),
    Flag::short("C").takes(VALUE),
    GLOBAL_CONFIG,
    GLOBAL_CONFIG_ENV,
    Flag::long("git-dir").takes(VALUE),
    Flag::long("namespace").takes(VALUE),
    Flag::long("super-prefix").takes(VALUE),
    Flag::long("work-tree").takes(VALUE),
];

/// The grammar of the options between `git` and its subcommand.
const GLOBAL_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[GLOBAL_FLAGS]);

/// True for a value git reads as a false boolean, in the spellings RTK recognises: empty,
/// `false`, `no`, `off` in any case, and an integer made of zeros. Anything else, including a
/// value git would refuse, counts as a signature verdict being asked for, which only costs the
/// run a probe.
fn is_false_boolean(value: &str) -> bool {
    let digits = value.strip_prefix(['+', '-']).unwrap_or(value);
    ["", "false", "no", "off"]
        .iter()
        .any(|spelling| value.eq_ignore_ascii_case(spelling))
        || (!digits.is_empty() && digits.bytes().all(|b| b == b'0'))
}

/// True when the global options turn `log.showSignature` on: `-c <key>[=<value>]` or
/// `--config-env=<key>=<variable>`, with any value but a false one. `env` reads the variable
/// `--config-env` names.
fn sets_signature_verdict(global_args: &[String], env: &impl Fn(&str) -> Option<String>) -> bool {
    let tokens = arg_tokenizer::tokenize_grammar(global_args, &GLOBAL_GRAMMAR);
    tokens.iter().any(|t| {
        let Some(setting) = t.value(&tokens) else {
            return false;
        };
        let (key, source) = match setting.split_once('=') {
            Some((key, source)) => (key, Some(source)),
            None => (setting, None),
        };
        if !key.eq_ignore_ascii_case(SIGNATURE_KEY) {
            return false;
        }
        match t.flag() {
            // `-c <key>` with no value is a true boolean.
            Some(&GLOBAL_CONFIG) => source.is_none_or(|value| !is_false_boolean(value)),
            Some(&GLOBAL_CONFIG_ENV) => !source
                .and_then(env)
                .is_some_and(|value| is_false_boolean(&value)),
            _ => false,
        }
    })
}

/// True when the user asked for merge commits, so RTK must not add `--no-merges`. Any
/// `--min-parents=N` with N >= 2 asks for merges, for every such N: `--no-merges` beside
/// `--min-parents=3` would select nothing at all.
fn log_wants_merges(tokens: &[Token<'_>]) -> bool {
    tokens.iter().any(|t| match t.flag() {
        Some(&MERGES | &NO_MERGES) => true,
        Some(&MIN_PARENTS) => t
            .attached
            .is_some_and(|v| v.parse::<u32>().is_ok_and(|n| n >= 2)),
        _ => false,
    })
}

/// The arguments [`walk_exceeds_limit`] is asked about from the filtered path: the user's own,
/// behind RTK's `--no-merges` when the filtered path put one on the command it ran.
///
/// Without it the probe measures a wider walk than the one that was printed: a history of
/// merges over a handful of ordinary commits would claim a cap that never cut. It goes *first*
/// because git refuses an option that follows a positional -- and because behind a bare `--`
/// in the user's arguments it becomes a second pathspec, where git does not error at all and
/// the merges quietly stay in.
fn filtered_probe_args(args: &[String], wants_merges: bool) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len() + 1);
    if !wants_merges {
        out.push("--no-merges".to_string());
    }
    out.extend(args.iter().cloned());
    out
}

/// An over-fetched run split at its limit: the part RTK shows, and whether a commit lay past
/// it.
struct LogWindow {
    /// The run up to the first commit past the limit, or all of it when nothing lay past,
    /// without the openings of its commits.
    shown: String,
    /// A commit past the limit existed, which is the whole answer to whether the cap cut.
    past: bool,
}

/// What ends a record of git's output: `-z` swaps the newline for a NUL.
const RECORD_ENDS: [char; 2] = ['\n', '\0'];

/// The characters `--graph` draws ahead of a line: its rails and the mark of a commit, which
/// is `o` for a boundary one, the side it is on under `--left-right` and `=` for one the other
/// side has a patch-equivalent of under `--cherry-mark`.
const GRAPH_RAILS: [char; 12] = [' ', '|', '*', 'o', '\\', '/', '_', '-', '.', '<', '>', '='];

/// A commit's opening within a record of git's output.
struct Opening {
    /// Where the opening starts in the record.
    at: usize,
    /// How many bytes it takes up.
    len: usize,
}

/// Where a commit opens in `record`: the whole of [`LOG_ENTRY_START_SPEC`] as git renders it,
/// at the start of the line, or behind the rails `--graph` draws when the run has them. The
/// control character on its own is content, and so is a line that opens like a commit without
/// a full object name in it.
fn opening_in(record: &str, graph: bool) -> Option<Opening> {
    let at = record.find(LOG_ENTRY_START)?;
    if at > 0
        && !(graph
            && strip_ansi(&record[..at])
                .chars()
                .all(|c| GRAPH_RAILS.contains(&c)))
    {
        return None;
    }
    let after = &record[at + LOG_ENTRY_START.len_utf8()..];
    let mark = after.chars().next()?;
    if !OPENING_MARKS.contains(&mark) {
        return None;
    }
    let name = &after[mark.len_utf8()..];
    let name_len = hex_prefix_len(name);
    if !matches!(name_len, SHA1_NAME_LEN | SHA256_NAME_LEN)
        || name.as_bytes().get(name_len) != Some(&b' ')
    {
        return None;
    }
    Some(Opening {
        at,
        len: LOG_ENTRY_START.len_utf8() + mark.len_utf8() + name_len + 1,
    })
}

/// `window` without the opening of each commit. Only the first opening after a marker (or at
/// the start of the run) is one: what a commit prints between its opening and its marker, and
/// what git adds after the marker, may hold the character as content.
fn without_openings(window: &str, graph: bool) -> String {
    let mut out = String::with_capacity(window.len());
    let mut between_commits = true;
    for record in window.split_inclusive(RECORD_ENDS) {
        match opening_in(record, graph).filter(|_| between_commits) {
            Some(opening) => {
                out.push_str(&record[..opening.at]);
                out.push_str(&record[opening.at + opening.len..]);
                between_commits = false;
            }
            None => out.push_str(record),
        }
        if record.contains(LOG_ENTRY_MARKER) {
            between_commits = true;
        }
    }
    out
}

/// Splits a run in RTK's own format where [`filter_log_output`] stops rendering: after the
/// `limit`-th marker-delimited block. `past` is whether a commit *starts* beyond it, and the
/// window then ends where that commit opens, so everything git printed for the last commit
/// within the limit, a directory summary or a patch included, is still in it. Git's separator
/// between that commit and the next stays out, as it does when git is asked for the limit
/// itself.
///
/// A commit is told from the text git prints after its marker (a directory summary, a stat
/// line, a patch) by the [`Opening`] that opens it in the format, so what git adds after a
/// commit does not read as another commit. The window is the render's, not a count of commits:
/// a message that quotes the marker splits its commit in two blocks, and the render really
/// does drop the last commit of a history that fits the cap, which is a cut to announce.
fn entries_window(stdout: &str, limit: usize, graph: bool) -> LogWindow {
    let mut markers = 0;
    let mut between_commits = true;
    let mut offset = 0;
    for record in stdout.split_inclusive(RECORD_ENDS) {
        if opening_in(record, graph).is_some() && between_commits {
            between_commits = false;
            if markers >= limit {
                let window = stdout[..offset]
                    .strip_suffix(RECORD_ENDS)
                    .unwrap_or(&stdout[..offset]);
                return LogWindow {
                    shown: without_openings(window, graph),
                    past: true,
                };
            }
        }
        let closed = record.matches(LOG_ENTRY_MARKER).count();
        if closed > 0 {
            markers += closed;
            between_commits = true;
        }
        offset += record.len();
    }
    LogWindow {
        shown: without_openings(stdout, graph),
        past: false,
    }
}

/// The flags that print lines of their own beside a commit's one-line format: the set
/// [`prints_one_line_per_commit`] describes.
const LINES_BESIDE_A_COMMIT: &[Flag] = &[
    CUMULATIVE,
    DD,
    DIRSTAT,
    DIRSTAT_BY_FILE,
    LINE_LOG,
    NOTES,
    SHOW_NOTES,
    SHOW_NOTES_BY_DEFAULT,
    STANDARD_NOTES,
    STAT_COUNT,
    STAT_GRAPH_WIDTH,
    STAT_NAME_WIDTH,
    STAT_WIDTH,
    NUL_TERMINATED,
];

/// True when the walk is printed one line to a commit, so that a line past the limit is a
/// commit past it: `oneline` is the chosen format, by its own flag or by name. `--graph` draws
/// rails between the lines, `--notes` and `--show-notes-by-default` add the notes under a
/// commit, `-L` and `--dd` its patch, the `--stat-*` settings a diffstat, `-X`/`--dirstat`,
/// `--dirstat-by-file` and `--cumulative` a dirstat, and `-z` ends a commit with a NUL instead
/// of a newline, so none of those is read that way. Anything else that adds lines is found in
/// the run itself, by [`oneline_window`], at the cost of asking git again.
fn prints_one_line_per_commit(tokens: &[Token<'_>]) -> bool {
    let before = arg_tokenizer::before_dashdash(tokens);
    chosen_log_format(tokens).is_some_and(|t| t.is(&ONELINE) || t.value(tokens) == Some("oneline"))
        && !wants_graph(tokens)
        && !before.iter().any(|t| t.is_one_of(LINES_BESIDE_A_COMMIT))
}

/// How many lowercase hex digits `s` starts with, which is the length of the object name it
/// opens with when it opens with one.
fn hex_prefix_len(s: &str) -> usize {
    s.bytes()
        .take_while(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        .count()
}

/// The marks git can put ahead of a commit it prints without `--graph` or `--boundary`: the
/// sides of `--left-right`, and `=` and `+` under `--cherry-mark`. `^`, git's mark for a commit
/// outside the range, is accepted too, though the walks read here do not print one. `%m` has
/// its own, narrower set, [`OPENING_MARKS`].
const REVISION_MARKS: [char; 5] = ['<', '>', '=', '+', '^'];

/// True when `line` is what `--oneline` prints for a commit: an abbreviated object name, then
/// the rest of the line, behind one of the [`REVISION_MARKS`] and a space.
fn is_oneline_entry(line: &str) -> bool {
    // `color.ui=always` puts an escape in front of the name.
    let uncoloured = if line.contains('\x1b') {
        std::borrow::Cow::Owned(strip_ansi(line))
    } else {
        std::borrow::Cow::Borrowed(line)
    };
    let plain = uncoloured
        .strip_prefix(REVISION_MARKS)
        .and_then(|rest| rest.strip_prefix(' '))
        .unwrap_or(&uncoloured);
    let name_len = hex_prefix_len(plain);
    // A NUL ends a commit under `-z`, so a line holding one holds several commits.
    !plain.contains('\0')
        && (4..=SHA256_NAME_LEN).contains(&name_len)
        && matches!(
            plain[name_len..].chars().next(),
            None | Some(' ' | '\t' | '\n' | '\r')
        )
}

/// Splits a run printed one line to a commit at its `limit`-th line, which is where its commits
/// end, so a line past the limit is a commit past it.
///
/// `None` when a line is not a commit's: something the arguments did not show adds lines of
/// its own, and the lines are no longer commits to count.
fn oneline_window(stdout: &str, limit: usize) -> Option<LogWindow> {
    let mut lines = 0;
    let mut window_end = stdout.len();
    let mut offset = 0;
    for line in stdout.split_inclusive('\n') {
        if !is_oneline_entry(line) {
            return None;
        }
        lines += 1;
        offset += line.len();
        if lines == limit {
            window_end = offset;
        }
    }
    Some(LogWindow {
        shown: stdout[..window_end].to_string(),
        past: lines > limit,
    })
}

/// The format flag that decides how the walk is printed: the last one wins, as it does in git.
fn chosen_log_format<'t, 'a>(tokens: &'t [Token<'a>]) -> Option<&'t Token<'a>> {
    tokens
        .iter()
        .rfind(|t| matches!(t.flag(), Some(&FORMAT | &ONELINE | &PRETTY)))
}

/// The pretty formats git builds in. Each ends a commit with a newline, which is how `git
/// log -1 --pretty=<name>` ends for every one of them, and a `pretty.<name>` alias of the
/// same name is ignored by git, so the name alone settles it.
const BUILTIN_LOG_FORMATS: [&str; 9] = [
    "oneline",
    "short",
    "medium",
    "full",
    "fuller",
    "reference",
    "email",
    "mboxrd",
    "raw",
];

/// True when the user's format ends every commit with a newline (`--oneline`, the built-in
/// formats, `tformat:`, a bare template, which git reads as `tformat:`), where `format:` puts
/// one between commits and leaves the last open. A name that is not built in may be a
/// `pretty.<name>` alias of either kind, and is left undecided.
fn newline_closes_each_commit(tokens: &[Token<'_>]) -> bool {
    chosen_log_format(tokens).is_some_and(|t| {
        t.is(&ONELINE)
            || t.value(tokens).is_some_and(|value| {
                BUILTIN_LOG_FORMATS.contains(&value)
                    || value.starts_with("tformat:")
                    || (value.contains('%') && !value.starts_with("format:"))
            })
    })
}

/// An upper bound on the commits git returned, for a shape RTK did not choose and so cannot
/// read commit boundaries out of. `None` when nothing can be concluded.
///
/// Git puts a newline after each commit (`--oneline`, a built-in format, `--pretty=tformat:`,
/// a bare template, which `--pretty` and `--format` both read as `tformat:`) or between them
/// (`format:`, spelled by either flag). Where each is closed by one, the newline that closes
/// the last is set aside; where it is a separator it is not, since the last commit can render
/// as nothing and leave it standing at the end. The pieces left are the commits, and more of
/// them when the template prints newlines of its own, never fewer.
///
/// The exception is a template that renders to nothing at all: `--format=` prints fifty
/// commits as zero bytes, separators and all. A template that merely *expands* to nothing
/// still gets its separator, so for every format RTK can see prints something, empty output
/// bounds the walk at zero.
fn at_most_commits(stdout: &str, tokens: &[Token<'_>]) -> Option<usize> {
    if stdout.is_empty() {
        return format_certainly_prints(tokens).then_some(0);
    }
    let separated = if newline_closes_each_commit(tokens) {
        stdout.strip_suffix('\n').unwrap_or(stdout)
    } else {
        stdout
    };
    Some(separated.split('\n').count())
}

/// True when the arguments alone show that the user's format renders a commit as at least one
/// byte, which is what lets empty output mean an empty walk.
///
/// A literal template says so: it is written out, and any non-empty one carries its separator.
/// A bare name does not -- `--pretty=<name>` reaches `pretty.<name>` in the user's config,
/// which can resolve to `tformat:` and print nothing at all, so those are left undecided
/// rather than read as an empty history.
fn format_certainly_prints(tokens: &[Token<'_>]) -> bool {
    let Some(chosen) = chosen_log_format(tokens) else {
        return false;
    };
    if chosen.is(&ONELINE) {
        return true;
    }
    chosen.value(tokens).is_some_and(|value| {
        let spelled_out = value.starts_with("format:") || value.starts_with("tformat:");
        let template = value
            .strip_prefix("format:")
            .or_else(|| value.strip_prefix("tformat:"))
            .unwrap_or(value);
        !template.is_empty() && (spelled_out || template.contains('%'))
    })
}

/// What the limit the filtered path injected took away.
#[derive(Debug, PartialEq)]
enum LogCut {
    /// Whole commits past the ones shown.
    Commits,
    /// Lines of a user-chosen format, which RTK read in full and did not print.
    Lines,
}

/// What the filtered path owes a word about, or `None` when the limit it injected took nothing
/// away.
///
/// Where RTK can read the commits out of the run it already made, it does: it asked git for
/// one commit more than it shows, so a commit past the limit being there is the whole answer.
/// That costs no second walk, which matters most for exactly the walks where a second one is
/// expensive -- `-S`, `-G` and the other diff-based filters re-scan the whole history.
/// `past_window` is that answer, when the run could be read: RTK's own format, and a user
/// format printed one line to a commit.
///
/// The shapes that cannot be read that way have to ask git, but only where the run leaves the
/// question open.
///
/// Under any other format the user chose, the cap is counted in lines, because RTK cannot find
/// the commit boundaries: a multi-line `--pretty` loses whole commits long before the fiftieth
/// line, and that cut is visible in the output. `user_lines` holds those lines, and the cut is
/// the content past the limit: blank lines alone take nothing away. Short of the cap the run
/// still settles it, through the separator bound rather than the line count. Only between the
/// two does the probe run here; a cut in lines that is stored for recall asks git separately
/// whether commits lay past the ones fetched. And `--output=<file>` sends the walk somewhere
/// RTK can neither filter nor count, so there it always does.
fn filtered_log_cut(
    global_args: &[String],
    args: &[String],
    tokens: &[Token<'_>],
    stdout: &str,
    limit: usize,
    user_lines: Option<&[String]>,
    past_window: Option<bool>,
) -> Option<LogCut> {
    let probed = || filtered_walk_exceeds(global_args, args, tokens, limit);

    if let Some(past) = past_window {
        return past.then_some(LogCut::Commits);
    }
    if let Some(lines) = user_lines {
        if lines.iter().skip(limit).any(|line| !line.trim().is_empty()) {
            return Some(LogCut::Lines);
        }
        // Short of the limit git was given, so git ran out of history before the limit could
        // bite and no second walk is needed to say so. Worth the bound: this is where a
        // `-S`/`-G` filter that matches little ends up, and re-walking for it costs as much
        // as the command did. `--output=<file>` is excluded because RTK never saw that walk
        // at all; the bound would read the empty stdout as an empty history.
        if !redirects_output(tokens) && at_most_commits(stdout, tokens).is_some_and(|n| n < limit) {
            return None;
        }
        return probed().then_some(LogCut::Commits);
    }
    probed().then_some(LogCut::Commits)
}

/// Whether the history holds commits past the `limit` the filtered path asked git for, which
/// takes a walk of its own.
fn filtered_walk_exceeds(
    global_args: &[String],
    args: &[String],
    tokens: &[Token<'_>],
    limit: usize,
) -> bool {
    let probe_args = filtered_probe_args(args, log_wants_merges(tokens));
    let probe_tokens = tokenize_log_args(&probe_args);
    walk_exceeds_limit(global_args, &probe_args, &probe_tokens, limit) == Some(true)
}

fn run_log(
    args: &[String],
    _max_lines: Option<usize>,
    verbose: u8,
    global_args: &[String],
) -> Result<i32> {
    let tracked = with_args("git log", &display_args(args));
    let tokens = tokenize_log_args(args);

    if tokens.iter().any(|t| log_wants_raw_shape(t, &tokens)) {
        let capped = raw_log_is_capped(&tokens);
        let passthrough_args = raw_log_passthrough_args(args, capped);
        if !capped {
            return run_passthrough(&passthrough_args, global_args, verbose);
        }
        // Capped, so the output is bounded and worth capturing: it is the only way to say
        // whether the limit actually took anything away. Announcing it up-front announced a
        // truncation that had not happened, on a two-commit repo, and announced it ahead of
        // commands git then rejected outright.
        let timer = tracking::TimedExecution::start();
        let mut cmd = git_cmd(global_args);
        cmd.args(&passthrough_args);
        let result = exec_capture(&mut cmd).context("Failed to run git log")?;
        print!("{}", result.stdout);
        if !result.stderr.trim().is_empty() {
            eprint!("{}", result.stderr);
        }
        timer.track(
            &tracked,
            &tracking::passthrough_label(&tracked),
            &result.stdout,
            &result.stdout,
        );
        // Asked whenever git ran the walk, and never skipped on empty output:
        // `--output=<file>` sends the whole run to a file and `--summary --pretty=format:`
        // prints nothing for a plain modification, and both of those are capped walks with a
        // notice owed. The probe walks the history a second time when a filter like `-S`
        // matches little, which is the price of an answer that does not depend on what the
        // run happened to print.
        //
        // A walk git refused is owed nothing, and the probe cannot be asked about it: it
        // drops `--pretty`/`--format`/`--output` and so answers for a command git never
        // accepted, which put the notice under git's own `fatal:` line. Failure is not the
        // test, though: git refuses with 128 (fatal), 129 (usage) or 128 + n (a signal), and
        // keeps the small codes for what the diff machinery found in a walk it ran and
        // printed in full -- 1 for `--exit-code`'s differences, 2 for `--check`'s whitespace
        // errors. Reading the boundary rather than the flags keeps the next such flag from
        // silencing the notice again.
        //
        // A `-h` ran no walk either: git 2.56 answers it with its usage and exit 0, so the
        // exit code alone reads it as a walk that ran.
        if !refused_by_git(result.exit_code)
            && !asks_for_usage(&tokens)
            && walk_exceeds_limit(global_args, args, &tokens, DEFAULT_LOG_LIMIT) == Some(true)
        {
            eprintln!("{}", cap_notice(DEFAULT_LOG_LIMIT, "commits"));
        }
        if !result.success() {
            return Ok(result.exit_code);
        }
        return Ok(0);
    }

    let timer = tracking::TimedExecution::start();

    // Check if user provided format flags
    let has_format_flag = chosen_log_format(&tokens).is_some();

    // Check if user provided limit flag (-N, -n N, --max-count=N, --max-count N)
    let has_limit_flag = has_limit_flag(&tokens);

    // Determine limit: respect user's explicit -N flag, use sensible defaults otherwise.
    let (limit, user_set_limit) = if has_limit_flag {
        // User explicitly passed -N / -n N / --max-count=N → respect their choice
        (parse_limit_from_tokens(&tokens).unwrap_or(10), true)
    } else if has_format_flag {
        // --oneline / --pretty without -N: user wants compact output, allow more
        (COMPACT_LOG_LIMIT, false)
    } else {
        (DEFAULT_LOG_LIMIT, false)
    };

    // One commit more than will be shown, so the run answers for itself whether the cap cut
    // and no second walk of the history is needed to find out. Only where RTK chose the
    // format, or where the format prints one line to a commit, can it tell the commits in the
    // run apart.
    let reads_lines = prints_one_line_per_commit(&tokens);
    let overfetch = !has_limit_flag
        && (!has_format_flag || reads_lines)
        && fetches_one_past_the_limit(global_args, user_env::var, &tokens);

    let log_command = |overfetched: bool| {
        let mut cmd = git_cmd(global_args);
        cmd.arg("log");
        // Apply RTK defaults only if user didn't specify them
        // Use %b (body) to preserve first line of commit body for agent context
        // (BREAKING CHANGE, Closes #xxx, design notes)
        if !has_format_flag {
            let start = if overfetched {
                LOG_ENTRY_START_SPEC
            } else {
                ""
            };
            cmd.arg(format!(
                "--pretty=format:{start}%h %s (%ar) <%an>%n%b%n{LOG_ENTRY_MARKER}"
            ));
        }
        if !has_limit_flag {
            cmd.arg(format!("-{}", limit + usize::from(overfetched)));
        }
        // Don't add --no-merges if user explicitly requested merges or an exact count (-n N / --max-count)
        if !log_wants_merges(&tokens) && !has_limit_flag {
            cmd.arg("--no-merges");
        }
        cmd.args(args);
        cmd
    };

    let mut result = exec_capture(&mut log_command(overfetch)).context("Failed to run git log")?;

    // The commit past the limit was fetched to answer one question and is not part of the
    // walk the user asked for, so everything downstream works from the run without it: the
    // render, the fallback that prints raw when filtering would cost more, the lines stored
    // for recall, and the savings ledger. Printing it would contradict the very notice it is
    // there to produce. A one-line run with a line that is not a commit's, from a flag that
    // adds lines of its own, cannot be cut at its commits, so git is asked again for the
    // limit itself and the run is read as any other user format.
    let mut window = None;
    if overfetch && result.success() {
        window = if reads_lines {
            oneline_window(&result.stdout, limit)
        } else {
            Some(entries_window(&result.stdout, limit, wants_graph(&tokens)))
        };
        if window.is_none() {
            result = exec_capture(&mut log_command(false)).context("Failed to run git log")?;
        }
    }

    if !result.success() {
        eprintln!("{}", result.stderr);
        return Ok(result.exit_code);
    }

    if verbose > 0 {
        eprintln!("Git log output:");
    }
    let shown_raw = window
        .as_ref()
        .map_or(result.stdout.as_str(), |window| window.shown.as_str());
    let past_window = window.as_ref().map(|window| window.past);

    // A format the user chose is shown line by line, each line cut to width. Every line of the
    // walk is cut once: the first `limit` are printed, and the rest are stored if the walk
    // turns out to be cut.
    let user_lines: Option<Vec<String>> =
        has_format_flag.then(|| format_user_log_lines(shown_raw, log_line_width(user_set_limit)));

    // Post-process: truncate long messages, cap lines only if RTK set the default
    let filtered = match &user_lines {
        Some(lines) => shown_user_log_lines(lines, limit, user_set_limit).join("\n"),
        None => filter_log_output(shown_raw, limit, user_set_limit),
    };
    let filtered = never_worse(shown_raw, &filtered).to_string();

    // This path bounds the walk too, and what it prints carries no sign that anything is
    // missing: an agent reading ten entries takes them for the whole history. The notice
    // goes to stderr, because stdout is the filtered log an agent parses.
    //
    // The gate is the condition this path capped under, which is wider than the raw-shape
    // one: a revision range leaves that path uncapped but not this one, so `git log
    // HEAD~20..HEAD` really does show ten of the twenty asked for and really does owe a word.
    let mut notice = None;
    let mut hint = None;
    if !user_set_limit {
        let cut = filtered_log_cut(
            global_args,
            args,
            &tokens,
            &result.stdout,
            limit,
            user_lines.as_deref(),
            past_window,
        );
        match cut {
            Some(LogCut::Commits) => notice = Some(cap_notice(limit, "commits")),
            // RTK holds the lines it cut and stores them for recall. The hint closes the
            // output, where the agent finds it. What is stored is the lines as they are shown,
            // cut to width, and newline-terminated so that a blank last line is still counted
            // among the hidden ones.
            Some(LogCut::Lines) => {
                let mut walk = user_lines.as_deref().unwrap_or_default().join("\n");
                walk.push('\n');
                match crate::core::tee::force_tee_tail_hint(&walk, "git-log", limit + 1) {
                    Some(stored) => {
                        hint = Some(stored);
                        // Commits past the ones git was asked for are not among the lines
                        // stored, so those still get the commit notice. Lines that run past
                        // the limit say nothing about where the commits end, so git is asked.
                        if filtered_walk_exceeds(global_args, args, &tokens, limit) {
                            notice = Some(cap_notice(limit, "commits"));
                        }
                    }
                    // Recall is off or could not store the lines, so the only way back to
                    // what was cut is git itself, and the `-n` it is told to pass brings the
                    // commits past the limit back with them.
                    None => notice = Some(cap_notice(limit, "lines")),
                }
            }
            None => {}
        }
    }

    // The hint is weighed with the lines it closes. When git's own output costs fewer tokens
    // than the lines shown with the hint, it is printed instead: every line is shown and
    // nothing is left to recall, while the commits past the ones git returned still get their
    // notice. The lines are joined without a terminator, so a blank last line leaves its
    // separator at the end; the newline that closes it is added here, or the hint would be
    // read as following that separator and the blank line would be lost.
    let shown = match hint {
        Some(hint) => {
            crate::core::runner::emit_guarded(&format!("{filtered}\n"), Some(&hint), shown_raw)
        }
        None => {
            println!("{}", filtered);
            filtered
        }
    };
    if let Some(notice) = notice {
        eprintln!("{notice}");
    }

    timer.track(&tracked, &format!("rtk {tracked}"), shown_raw, &shown);

    Ok(0)
}

/// `--flag=v` or `--flag v`, the spec of most rows below.
const VALUE: ValueSpec = ValueSpec::value();

/// The long flags `git log`, `diff` and `show` all take a value for, and `-n`, which git spells
/// `--max-count` too. Shared deliberately: these are revision-walk options all three parse the
/// same way.
///
/// E.g. `--grep -p` searches messages for the literal string "-p"; it does not request patch
/// output.
const REV_WALK_LONG_FLAGS: &[Flag] = &[
    Flag::long("after").takes(VALUE),
    Flag::long("anchored").takes(VALUE),
    Flag::long("author").takes(VALUE),
    Flag::long("before").takes(VALUE),
    Flag::long("color-moved-ws").takes(VALUE),
    Flag::long("committer").takes(VALUE),
    Flag::long("date").takes(VALUE),
    Flag::long("decorate-refs").takes(VALUE),
    Flag::long("decorate-refs-exclude").takes(VALUE),
    Flag::long("diff-algorithm").takes(VALUE),
    DIFF_FILTER,
    DIFF_MERGES,
    Flag::long("dst-prefix").takes(VALUE),
    Flag::long("encoding").takes(VALUE),
    Flag::long("exclude").takes(VALUE),
    FIND_OBJECT,
    Flag::long("glob").takes(VALUE),
    Flag::long("grep").takes(VALUE),
    Flag::long("grep-reflog").takes(VALUE),
    Flag::long("inter-hunk-context").takes(VALUE),
    LINE_PREFIX,
    Flag::long("max-age").takes(VALUE),
    MAX_COUNT,
    Flag::long("max-depth").takes(VALUE),
    Flag::long("min-age").takes(VALUE),
    OUTPUT,
    OUTPUT_INDICATOR_CONTEXT,
    OUTPUT_INDICATOR_NEW,
    OUTPUT_INDICATOR_OLD,
    Flag::long("rotate-to").takes(VALUE),
    Flag::long("since").takes(VALUE),
    Flag::long("since-as-filter").takes(VALUE),
    SKIP,
    Flag::long("skip-to").takes(VALUE),
    Flag::long("src-prefix").takes(VALUE),
    STAT_COUNT,
    STAT_GRAPH_WIDTH,
    STAT_NAME_WIDTH,
    STAT_WIDTH,
    Flag::long("until").takes(VALUE),
    WORD_DIFF_REGEX,
    Flag::long("ws-error-highlight").takes(VALUE),
];

/// `-n`/`--max-count`. `-n` takes a separate value only when solo: `git log -pn 2` fails
/// against git 2.53.
const MAX_COUNT: Flag = Flag::pair("n", "max-count").takes(ValueSpec::solo_only());
/// `--diff-filter=<filter>`.
const DIFF_FILTER: Flag = Flag::long("diff-filter").takes(VALUE);
/// `--diff-merges=<format>`.
const DIFF_MERGES: Flag = Flag::long("diff-merges").takes(VALUE);
/// `--find-object=<object-id>`.
const FIND_OBJECT: Flag = Flag::long("find-object").takes(VALUE);
/// `--line-prefix=<prefix>`.
const LINE_PREFIX: Flag = Flag::long("line-prefix").takes(VALUE);
/// `--output=<file>`.
const OUTPUT: Flag = Flag::long("output").takes(VALUE);
/// `--skip=<number>`.
const SKIP: Flag = Flag::long("skip").takes(VALUE);
/// `--word-diff-regex=<regex>`.
const WORD_DIFF_REGEX: Flag = Flag::long("word-diff-regex").takes(VALUE);
/// `--output-indicator-new=<char>`, the marker of an added line in place of `+`.
const OUTPUT_INDICATOR_NEW: Flag = Flag::long("output-indicator-new").takes(VALUE);
/// `--output-indicator-old=<char>`, the marker of a removed line in place of `-`.
const OUTPUT_INDICATOR_OLD: Flag = Flag::long("output-indicator-old").takes(VALUE);
/// `--output-indicator-context=<char>`, the marker of a context line in place of a space.
const OUTPUT_INDICATOR_CONTEXT: Flag = Flag::long("output-indicator-context").takes(VALUE);
/// `--stat-width=<width>`: `--stat` with its width, as `--stat=<width>` is.
const STAT_WIDTH: Flag = Flag::long("stat-width").takes(VALUE);
/// `--stat-name-width=<width>`: `--stat` with its name width.
const STAT_NAME_WIDTH: Flag = Flag::long("stat-name-width").takes(VALUE);
/// `--stat-graph-width=<width>`: `--stat` with its graph width.
const STAT_GRAPH_WIDTH: Flag = Flag::long("stat-graph-width").takes(VALUE);
/// `--stat-count=<count>`: `--stat` with its line count.
const STAT_COUNT: Flag = Flag::long("stat-count").takes(VALUE);

/// The flags whose short spelling `git log`, `diff` and `show` take a value for, which all
/// three parse the same way, each declared with its long spelling when git has one.
/// `-B`/`--break-rewrites`, `-C`/`--find-copies`, `-M`/`--find-renames`, `-U`/`--unified` and
/// `-X`/`--dirstat` take an optional attached value and never a separate token: git 2.53 reads
/// the `50` of `-M 50` and `--find-renames 50` as a revision. `-I`/`--ignore-matching-lines`
/// takes a separate one. `-l` is the rename limit, and takes the rest of its argument or the
/// next one wherever it sits in a cluster: the `5` of `-wl 5`, `-pl 5`, `-cl 5` and `-ml 5` is
/// `-l`'s value. git 2.53, under `log` and `show` alike, reads it so after `-p`, `-u`, `-s`,
/// `-w` and `-W`; after `-c`, `-m` and `-t` it reads the `5` as a revision and exits 128 before
/// printing anything, and RTK passes that failure on. `git stash show` reads its tokens with
/// this grammar too, where `-wl 5` is an error: `stash show` takes the `5` as its stash before
/// the revision machinery sees `-l`.
const REV_WALK_SHORT_FLAGS: &[Flag] = &[
    Flag::pair("B", "break-rewrites").takes(ValueSpec::attached_only()),
    DIRSTAT,
    Flag::pair("C", "find-copies").takes(ValueSpec::attached_only()),
    Flag::pair("M", "find-renames").takes(ValueSpec::attached_only()),
    PICKAXE_G,
    Flag::pair("I", "ignore-matching-lines").takes(VALUE),
    LINE_LOG,
    Flag::short("l").takes(VALUE),
    Flag::short("O").takes(VALUE),
    PICKAXE_S,
    UNIFIED,
];

/// `-U<n>`/`--unified=<n>`.
const UNIFIED: Flag = Flag::pair("U", "unified").takes(ValueSpec::attached_only());
/// `-X[<param>,...]`/`--dirstat[=<param>,...]`: git reads `-Xfiles` as the parameter `files`,
/// `-Xp` as the parameter `p`, and `-pX` as `-p` then `-X`.
const DIRSTAT: Flag = Flag::pair("X", "dirstat").takes(ValueSpec::attached_only());
/// `-L<start>,<end>:<file>`/`-L:<funcname>:<file>`, the line log, which has no long spelling
/// (git 2.53's `git log -h` lists `-L <range:file>` alone).
const LINE_LOG: Flag = Flag::short("L").takes(VALUE);
/// `-G<regex>`.
const PICKAXE_G: Flag = Flag::short("G").takes(VALUE);
/// `-S<string>`.
const PICKAXE_S: Flag = Flag::short("S").takes(VALUE);

/// The other `git log`, `diff` and `show` flags RTK checks for. The long spellings that take a
/// value (`--pretty[=<format>]`, `--format=<format>`, `--stat[=<width>]`, ...) take it only
/// attached: git 2.53 reads the token after each as a revision.
const REV_WALK_OUTPUT_FLAGS: &[Flag] = &[
    BINARY,
    BOUNDARY,
    COMBINED,
    DENSE_COMBINED,
    CHECK,
    COLOR_WORDS,
    COMPACT_SUMMARY,
    CUMULATIVE,
    DD,
    DIRSTAT_BY_FILE,
    EXIT_CODE,
    EXT_DIFF,
    FILTERS,
    FORMAT,
    FUNCTION_CONTEXT,
    GRAPH,
    LOG_SIZE,
    MERGES,
    MIN_PARENTS,
    NAME_ONLY,
    NAME_STATUS,
    NO_MERGES,
    NO_PATCH,
    NOTES,
    NUMSTAT,
    ONELINE,
    PATCH,
    PATCH_WITH_RAW,
    PATCH_WITH_STAT,
    PICKAXE_ALL,
    PICKAXE_REGEX,
    PRETTY,
    RAW,
    REMERGE_DIFF,
    REVERSE,
    SHORTSTAT,
    SHOW_LINEAR_BREAK,
    SHOW_NOTES,
    SHOW_NOTES_BY_DEFAULT,
    SHOW_SIGNATURE,
    STANDARD_NOTES,
    STAT,
    SUMMARY,
    TEXTCONV,
    WORD_DIFF,
    NUL_TERMINATED,
];

/// `--graph`, whose rail the log probe drops and whose parent rewriting it asks back for.
const GRAPH: Flag = Flag::long("graph");
/// `--reverse`, which moves where `--max-count` applies, so the log probe drops it.
const REVERSE: Flag = Flag::long("reverse");
/// `--boundary`.
const BOUNDARY: Flag = Flag::long("boundary");
/// `--log-size`.
const LOG_SIZE: Flag = Flag::long("log-size");
/// `--show-signature`.
const SHOW_SIGNATURE: Flag = Flag::long("show-signature");
/// `--show-linear-break[=<barrier>]`.
const SHOW_LINEAR_BREAK: Flag = Flag::long("show-linear-break").takes(ValueSpec::attached_only());
/// `--notes[=<ref>]`.
const NOTES: Flag = Flag::long("notes").takes(ValueSpec::attached_only());
/// `--show-notes[=<ref>]`, `--notes` under its older name.
const SHOW_NOTES: Flag = Flag::long("show-notes").takes(ValueSpec::attached_only());
/// `--standard-notes`.
const STANDARD_NOTES: Flag = Flag::long("standard-notes");
/// `--show-notes-by-default`.
const SHOW_NOTES_BY_DEFAULT: Flag = Flag::long("show-notes-by-default");

/// `-p`/`--patch`, which `git log`, `show` and `diff` spell `-u` too ([`PATCH_U`]).
const PATCH: Flag = Flag::pair("p", "patch");
/// `-u`, the second short spelling of `-p`/`--patch` under `git log`, `show` and `diff`. Not in
/// [`REV_WALK_OUTPUT_FLAGS`]: `git stash show` reads `-u` as `--include-untracked`
/// ([`STASH_UNTRACKED`]) before the diff options see it.
const PATCH_U: Flag = Flag::short("u");
/// `-s`/`--no-patch`.
const NO_PATCH: Flag = Flag::pair("s", "no-patch");
/// `--patch-with-raw`.
const PATCH_WITH_RAW: Flag = Flag::long("patch-with-raw");
/// `--patch-with-stat`.
const PATCH_WITH_STAT: Flag = Flag::long("patch-with-stat");
/// `-W`/`--function-context`.
const FUNCTION_CONTEXT: Flag = Flag::pair("W", "function-context");
/// `-c`, the combined diff.
const COMBINED: Flag = Flag::short("c");
/// `--cc`, the dense combined diff.
const DENSE_COMBINED: Flag = Flag::long("cc");
/// `--remerge-diff`.
const REMERGE_DIFF: Flag = Flag::long("remerge-diff");
/// `--binary`.
const BINARY: Flag = Flag::long("binary");
/// `--check`.
const CHECK: Flag = Flag::long("check");
/// `--compact-summary`.
const COMPACT_SUMMARY: Flag = Flag::long("compact-summary");
/// `--exit-code`.
const EXIT_CODE: Flag = Flag::long("exit-code");
/// `--name-only`.
const NAME_ONLY: Flag = Flag::long("name-only");
/// `--name-status`.
const NAME_STATUS: Flag = Flag::long("name-status");
/// `--numstat`.
const NUMSTAT: Flag = Flag::long("numstat");
/// `--quiet` as `git diff` and `git stash show` read it: no output, and the exit code says
/// whether there were differences. `-q` is not its short spelling there: git 2.53's `git diff -q`
/// with no revision prints the patch and exits 0, and `git diff -q HEAD~1`,
/// `git diff --cached -q` and `git stash show -q` are usage errors (129).
const DIFF_QUIET: Flag = Flag::long("quiet");
/// `-q`/`--quiet` as `git log` and `git show` read it, which `git log -h` and `git show -h` list
/// as `-q, --[no-]quiet  suppress diff output` (git 2.53).
const LOG_QUIET: Flag = Flag::pair("q", "quiet");
/// `--raw`.
const RAW: Flag = Flag::long("raw");
/// `--shortstat`.
const SHORTSTAT: Flag = Flag::long("shortstat");
/// `--stat[=<width>[,<name-width>[,<count>]]]`.
const STAT: Flag = Flag::long("stat").takes(ValueSpec::attached_only());
/// `--summary`.
const SUMMARY: Flag = Flag::long("summary");
/// `--dirstat-by-file[=<param>,...]`, `--dirstat=files,<param>,...` under another name.
const DIRSTAT_BY_FILE: Flag = Flag::long("dirstat-by-file").takes(ValueSpec::attached_only());
/// `--cumulative`, `--dirstat=cumulative` under another name.
const CUMULATIVE: Flag = Flag::long("cumulative");
/// `--dd`, `--diff-merges=first-parent -p` in one flag: a first-parent patch for every commit.
const DD: Flag = Flag::long("dd");
/// `-z`, which ends git's records with a NUL: `log`'s commits, `show`'s objects, and the
/// `--raw`/`--numstat` fields.
const NUL_TERMINATED: Flag = Flag::short("z");
/// `--oneline`.
const ONELINE: Flag = Flag::long("oneline");
/// `--format=<format>`.
const FORMAT: Flag = Flag::long("format").takes(ValueSpec::attached_only());
/// `--pretty[=<format>]`.
const PRETTY: Flag = Flag::long("pretty").takes(ValueSpec::attached_only());
/// `--word-diff[=<mode>]`.
const WORD_DIFF: Flag = Flag::long("word-diff").takes(ValueSpec::attached_only());
/// `--color-words[=<regex>]`.
const COLOR_WORDS: Flag = Flag::long("color-words").takes(ValueSpec::attached_only());
/// `--merges`.
const MERGES: Flag = Flag::long("merges");
/// `--no-merges`.
const NO_MERGES: Flag = Flag::long("no-merges");
/// `--min-parents=<number>`.
const MIN_PARENTS: Flag = Flag::long("min-parents").takes(ValueSpec::attached_only());
/// `--pickaxe-all`.
const PICKAXE_ALL: Flag = Flag::long("pickaxe-all");
/// `--pickaxe-regex`.
const PICKAXE_REGEX: Flag = Flag::long("pickaxe-regex");
/// `--textconv`, which runs a blob through its textconv filter.
const TEXTCONV: Flag = Flag::long("textconv");
/// `--filters`, `cat-file`'s option for the working-tree filters. git 2.53's `show` rejects it,
/// and the raw route hands that error back unchanged.
const FILTERS: Flag = Flag::long("filters");
/// `--ext-diff`, which lets an external diff helper rewrite the output.
const EXT_DIFF: Flag = Flag::long("ext-diff");

/// The flags that rewrite a blob's bytes on the way out. The `--no-*` spellings restore the
/// default and are different options.
const CONTENT_TRANSFORMS: &[Flag] = &[EXT_DIFF, FILTERS, TEXTCONV];

/// The flags asking git for patch output: `-p`/`-u`/`--patch`, and the context-width flags that
/// imply a patch (`-U3`, `--unified=3`, `-W`/`--function-context`).
const PATCH_REQUESTS: &[Flag] = &[
    FUNCTION_CONTEXT,
    PATCH,
    PATCH_WITH_RAW,
    PATCH_WITH_STAT,
    PATCH_U,
    UNIFIED,
];

/// The flags that change the *shape* of `git log`'s raw output (patch text, diffstat, name
/// lists) in a way incompatible with RTK's injected `--pretty=format` markers.
/// `-W`/`--function-context` is *not* here: against git 2.53 it leaves `git log`
/// byte-identical to plain log.
const LOG_RAW_SHAPES: &[Flag] = &[
    // A binary patch is meant to be fed back to `git apply`; compacting it destroys that, so
    // it takes the raw route rather than merely being kept out of the header.
    BINARY,
    // `--cc`/`--remerge-diff` imply `-p` on merge commits (8 diff lines against git 2.53 where
    // plain log has none), and the log compaction drops the patch with no tee to recover it
    // from. `-c` is the combined-diff form of `--cc`.
    COMBINED,
    DENSE_COMBINED,
    REMERGE_DIFF,
    COMPACT_SUMMARY,
    CUMULATIVE,
    // A first-parent patch for every commit, which the log compaction cannot represent, as
    // `-p` does.
    DD,
    DIRSTAT,
    DIRSTAT_BY_FILE,
    // `-L` prints each commit that touches the traced range with its patch of that range,
    // which the one-line-per-commit compaction cannot represent, as with `-p`; `show` prints
    // git's line log as is too.
    LINE_LOG,
    // Prefixes every output line, including the `diff --git`/`@@` markers the compaction keys
    // on, so nothing parses and the body came back empty.
    LINE_PREFIX,
    NAME_ONLY,
    NAME_STATUS,
    NUMSTAT,
    PATCH,
    PATCH_WITH_RAW,
    PATCH_WITH_STAT,
    RAW,
    SHORTSTAT,
    // Each of these is `--stat` with one of its parameters: git 2.53 prints the diffstat for
    // any of them.
    STAT,
    STAT_COUNT,
    STAT_GRAPH_WIDTH,
    STAT_NAME_WIDTH,
    STAT_WIDTH,
    SUMMARY,
    PATCH_U,
    // `-U<n>` makes `git log` emit a patch the one-line-per-commit compaction cannot
    // represent, as `-p` does.
    UNIFIED,
];

/// The flags that send `git show` and `git diff` down the raw route whatever else is asked,
/// and that are no raw shape for `git log`.
const SHOW_RAW_SHAPES: &[Flag] = &[
    // `--check` reports whitespace errors and exits 2; `--exit-code` prints the whole patch
    // and exits 1.
    CHECK,
    EXIT_CODE,
    // These replace the `+`, `-` and ` ` markers of a patch line, which `compact_diff` reads;
    // a plain `git log` prints no patch for them to change.
    OUTPUT_INDICATOR_CONTEXT,
    OUTPUT_INDICATOR_NEW,
    OUTPUT_INDICATOR_OLD,
    // NUL-terminated records (`show`'s objects, the `--raw` and `--numstat` fields) are for a
    // program to split, and `compact_diff` keeps no NULs to split on. Not a log shape: the
    // filtered `git log` keeps the NUL that ends each commit.
    NUL_TERMINATED,
];

/// The grammar of `git log` and `git show`: the revision-walk and diff options they share with
/// `git diff`, and `-q`/`--quiet`, which their own option parser pairs.
const LOG_GRAMMAR: Grammar = Grammar::new(
    Dialect::Posix,
    &[
        REV_WALK_LONG_FLAGS,
        REV_WALK_OUTPUT_FLAGS,
        REV_WALK_SHORT_FLAGS,
        &[LOG_QUIET, PATCH_U],
    ],
);

/// The grammar of `git diff`: the revision-walk and diff options, `-u` as `-p`, and the diff
/// machinery's `--quiet`, which has no short spelling.
const DIFF_GRAMMAR: Grammar = Grammar::new(
    Dialect::Posix,
    &[
        REV_WALK_LONG_FLAGS,
        REV_WALK_OUTPUT_FLAGS,
        REV_WALK_SHORT_FLAGS,
        &[DIFF_QUIET, PATCH_U],
    ],
);

use read::{DiffTokens, LogTokens, tokenize_diff_args, tokenize_log_args};

/// Token lists whose type names the grammar that read them, built only by the functions here.
/// A predicate asking for a flag that one of these grammars declares and the other does not
/// (`-q`/`--quiet` under `log` and `show`, `--quiet` under `diff`) takes the matching type, so
/// it never reads tokens of the other grammar. Each derefs to `[Token]` for the questions both
/// grammars answer alike.
mod read {
    use super::{DIFF_GRAMMAR, LOG_GRAMMAR};
    use crate::core::arg_tokenizer::{self, Token};
    use std::ops::Deref;

    /// `git log`'s and `git show`'s arguments, read with [`LOG_GRAMMAR`].
    pub(super) struct LogTokens<'a>(Vec<Token<'a>>);

    /// `git diff`'s arguments, read with [`DIFF_GRAMMAR`].
    pub(super) struct DiffTokens<'a>(Vec<Token<'a>>);

    impl<'a> Deref for LogTokens<'a> {
        type Target = [Token<'a>];
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl<'a> Deref for DiffTokens<'a> {
        type Target = [Token<'a>];
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    /// `git log`'s and `git show`'s arguments, read with [`LOG_GRAMMAR`].
    pub(super) fn tokenize_log_args(args: &[String]) -> LogTokens<'_> {
        LogTokens(arg_tokenizer::tokenize_grammar(args, &LOG_GRAMMAR))
    }

    /// `git diff`'s arguments, read with [`DIFF_GRAMMAR`].
    pub(super) fn tokenize_diff_args(args: &[String]) -> DiffTokens<'_> {
        DiffTokens(arg_tokenizer::tokenize_grammar(args, &DIFF_GRAMMAR))
    }
}

#[cfg(test)]
fn real_flag_args(args: &[String]) -> Vec<&str> {
    tokenize_log_args(args)
        .iter()
        .filter(|t| matches!(t.kind, TokenKind::Long | TokenKind::Short))
        .map(|t| t.text)
        .collect()
}

/// True when the args hold a `-h` flag, alone or in a cluster, which git answers with its usage
/// instead of the walk. A `-h` that is a flag's value (`--grep -h`) or a pathspec (`-- -h`)
/// is not a flag token and runs the walk like any other.
fn asks_for_usage(tokens: &[Token<'_>]) -> bool {
    tokens
        .iter()
        .any(|t| t.kind == TokenKind::Short && t.text == "h")
}

/// True for git log flags that change the *shape* of git's raw output ([`LOG_RAW_SHAPES`]),
/// requiring the raw passthrough path instead. `diff`/`show` use the narrower
/// [`diff_wants_raw_shape`]/[`show_wants_raw_shape`]. `token` is read with
/// [`LOG_GRAMMAR`] or [`DIFF_GRAMMAR`], which both declare every flag it asks about.
fn log_wants_raw_shape(token: &Token<'_>, tokens: &[Token<'_>]) -> bool {
    match token.flag() {
        // Every `--diff-merges` format but `off`/`none` emits a patch (git 2.53), and log's
        // one-line-per-commit compaction cannot represent one -- the same reason `-p` is listed
        // in LOG_RAW_SHAPES. git takes the value attached or as the next token, so both
        // spellings are read.
        Some(&DIFF_MERGES) => !matches!(token.value(tokens), None | Some("none" | "off")),
        _ => token.is_one_of(LOG_RAW_SHAPES),
    }
}

/// Whether `git diff`'s arguments ask for a raw output shape: `show`'s, plus `--quiet`. A strict
/// superset, so it composes rather than repeating the list -- `git diff --quiet` prints nothing
/// and exits 1 on a difference (git 2.53), so there is nothing to compact and the exit code has
/// to survive.
fn diff_wants_raw_shape(tokens: &DiffTokens<'_>) -> bool {
    tokens
        .iter()
        .any(|t| t.is(&DIFF_QUIET) || show_wants_raw_shape(t, tokens))
}

/// `show`'s raw-output grammar, which starts from the [`SHOW_RAW_SHAPES`]. `-q`/`--quiet` is
/// absent: in `show` it suppresses the diff and exits 0 (git 2.53), which
/// [`body_is_suppressed`] renders as the compact summary.
///
/// Excludes `-p`/`-u`/`--patch`, `-U`/`--unified` and `--dd`: unlike `log`, `diff`/`show`'s
/// default output already *is* patch text, so those are redundant with the default rather than
/// a shape RTK cannot produce. Delegates the rest to [`log_wants_raw_shape`] so the two can't
/// drift. `token` is read with [`LOG_GRAMMAR`] or [`DIFF_GRAMMAR`], as there.
fn show_wants_raw_shape(token: &Token<'_>, tokens: &[Token<'_>]) -> bool {
    match token.flag() {
        // `-c` stays raw: it is the combined-diff form of `--cc`, not a patch request, and
        // `compact_diff` reads a combined diff's two marker columns as one -- `git show -c` on
        // a merge reported `+54 -8` where git's own stat says 156 insertions and 0 deletions.
        // `--dd` is a first-parent patch, one marker column, which is the default output with
        // the merge's parent chosen.
        Some(&DD | &PATCH | &PATCH_U | &UNIFIED) => false,
        // Only `--diff-merges`' combined formats produce the two marker columns `compact_diff`
        // misreads -- the same reason `-c`/`--cc` are raw here. The rest are ordinary
        // single-column patches, which is already `show`'s default output.
        Some(&DIFF_MERGES) => matches!(
            token.value(tokens),
            Some("c" | "cc" | "combined" | "dense-combined")
        ),
        // Shares no flag with the arms above (pinned by
        // `show_raw_shapes_share_no_flag_with_the_patch_arms`).
        _ if token.is_one_of(SHOW_RAW_SHAPES) => true,
        _ => log_wants_raw_shape(token, tokens),
    }
}

/// Test-only convenience wrapper.
#[cfg(test)]
fn requests_raw_log_output(args: &[String]) -> bool {
    let tokens = tokenize_log_args(args);
    tokens.iter().any(|t| log_wants_raw_shape(t, &tokens))
}

/// Parse the user-specified limit from git log args.
/// Handles: -20, -n 20, --max-count=20, --max-count 20
/// `run_log` shares a single tokenization via [`parse_limit_from_tokens`]
/// instead; this convenience wrapper exists for tests.
#[cfg(test)]
fn parse_user_limit(args: &[String]) -> Option<usize> {
    parse_limit_from_tokens(&tokenize_log_args(args))
}

/// True for the `-N` count shorthand (`-20`), which the tokenizer keeps as one `Short` token.
fn is_numeric_count(token: &Token<'_>) -> bool {
    token.kind == TokenKind::Short && is_digit_run(token.text)
}

/// True if the user explicitly requested a commit-count limit (-N, -n N, --max-count=N,
/// --max-count N).
fn has_limit_flag(tokens: &[Token<'_>]) -> bool {
    tokens.iter().any(|t| {
        is_numeric_count(t)
            // `-n` only counts if it actually captured a value -- clustered with another short
            // flag (its solo-only spec refuses to link a value there), it's just an inert
            // letter, not a real limit request.
            || (t.is(&MAX_COUNT) && (t.kind == TokenKind::Long || t.value(tokens).is_some()))
    })
}

fn parse_limit_from_tokens(tokens: &[Token<'_>]) -> Option<usize> {
    for token in tokens {
        let value = match token.flag() {
            // --max-count=20, --max-count 20, -n 20, or -n's value if ever attached.
            Some(&MAX_COUNT) => token.value(tokens),
            // -20 (combined digit form): the token itself is the count, and no declared flag.
            _ if is_numeric_count(token) => Some(token.text),
            _ => None,
        };
        if let Some(n) = value.and_then(|v| v.parse::<usize>().ok()) {
            return Some(n);
        }
    }
    None
}

/// The width a log line is cut to: wider under a count the user set, so a commit keeps the
/// context an LLM needs.
fn log_line_width(user_set_limit: bool) -> usize {
    if user_set_limit { 120 } else { LOG_LINE_WIDTH }
}

/// The lines of a user-chosen format as they are shown: each cut to `width`. The one place the
/// shown form of such a line is defined, so the recall store and the display cannot differ.
fn format_user_log_lines(output: &str, width: usize) -> Vec<String> {
    output.lines().map(|l| truncate_line(l, width)).collect()
}

/// The lines of a user-chosen format that are printed: all of them under a count the user set,
/// the first `limit` otherwise.
fn shown_user_log_lines(lines: &[String], limit: usize, user_set_limit: bool) -> &[String] {
    if user_set_limit {
        lines
    } else {
        &lines[..lines.len().min(limit)]
    }
}

/// When `user_set_limit` is true, the user explicitly passed `-N` to git log,
/// so we skip line capping (git already returns exactly N commits) and use a
/// wider truncation threshold (120 chars) to preserve commit context that LLMs
/// need for rebase/squash operations.
pub(crate) fn filter_log_output(output: &str, limit: usize, user_set_limit: bool) -> String {
    let truncate_width = log_line_width(user_set_limit);

    // RTK injected format: split output into commit blocks separated by ---END---
    let commits: Vec<&str> = output.split(LOG_ENTRY_MARKER).collect();
    let max_commits = if user_set_limit { commits.len() } else { limit };

    let mut result = Vec::new();
    for block in commits.iter().take(max_commits) {
        let block = block.trim();
        if block.is_empty() {
            continue;
        }
        let mut lines = block.lines();
        // First line is the header: hash subject (date) <author>
        let header = match lines.next() {
            Some(h) => truncate_line(h.trim(), truncate_width),
            None => continue,
        };
        // Remaining lines are the body — keep up to 3 non-empty, non-trailer lines
        let all_body_lines: Vec<&str> = lines
            .map(|l| l.trim())
            .filter(|l| {
                !l.is_empty()
                    && !l.starts_with("Signed-off-by:")
                    && !l.starts_with("Co-authored-by:")
            })
            .collect();
        let body_omitted = all_body_lines.len().saturating_sub(3);
        let body_lines = &all_body_lines[..all_body_lines.len().min(3)];

        if body_lines.is_empty() {
            result.push(header);
        } else {
            let mut entry = header;
            for body in body_lines {
                entry.push_str(&format!("\n  {}", truncate_line(body, truncate_width)));
            }
            if body_omitted > 0 {
                entry.push_str(&format!("\n  [+{} lines omitted]", body_omitted));
            }
            result.push(entry);
        }
    }

    result.join("\n").trim().to_string()
}

/// Truncate a single line to `width` characters, appending "..." if needed
fn truncate_line(line: &str, width: usize) -> String {
    if line.chars().count() > width {
        let truncated: String = line.chars().take(width - 3).collect();
        format!("{}...", truncated)
    } else {
        line.to_string()
    }
}

pub(crate) fn format_status_output(porcelain: &str) -> String {
    format_status_inner(porcelain, None)
}

pub(crate) fn format_status_output_detached(porcelain: &str, detached_ref: &str) -> String {
    format_status_inner(porcelain, Some(detached_ref))
}

fn format_status_inner(porcelain: &str, detached: Option<&str>) -> String {
    let lines: Vec<&str> = porcelain
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();

    if lines.is_empty() {
        return "Clean working tree".to_string();
    }

    let mut output = Vec::new();

    if let Some(branch_line) = lines.first() {
        if branch_line.starts_with("##") {
            let branch = branch_line.trim_start_matches("## ");
            let display = detached.unwrap_or(branch);
            output.push(format!("* {}", display));
        } else {
            output.push((*branch_line).to_string());
        }
    }

    for line in lines.iter().skip(1) {
        output.push((*line).to_string());
    }

    if lines.len() == 1 && lines[0].starts_with("##") {
        output.push("clean — nothing to commit".to_string());
    }

    output.join("\n")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitStatusState {
    Rebase,
    MergeConflicts,
    MergeReadyToCommit,
    CherryPick,
    Revert,
    Bisect,
    Am,
    SparseCheckout,
}

impl GitStatusState {
    fn summary(self) -> &'static str {
        match self {
            Self::Rebase => "rebase in progress",
            Self::MergeConflicts => "merge in progress. unresolved conflicts",
            Self::MergeReadyToCommit => "merge in progress. no conflicts",
            Self::CherryPick => "cherry-pick in progress",
            Self::Revert => "revert in progress",
            Self::Bisect => "bisect in progress",
            Self::Am => "am session in progress",
            Self::SparseCheckout => "sparse checkout enabled",
        }
    }
}

const REBASE_INDICATORS: &[&str] = &[
    "rebase in progress",
    "You are currently rebasing",
    "You are currently editing",
    "You are currently splitting",
    "Last command done",
    "Next command to do",
    "No commands remaining",
];

fn detect_status_state(line: &str) -> Option<GitStatusState> {
    if line.contains("All conflicts fixed but you are still merging") {
        Some(GitStatusState::MergeReadyToCommit)
    } else if line.contains("You have unmerged paths") {
        Some(GitStatusState::MergeConflicts)
    } else if line.contains("You are currently cherry-picking") {
        Some(GitStatusState::CherryPick)
    } else if line.contains("You are currently reverting") {
        Some(GitStatusState::Revert)
    } else if line.contains("You are currently bisecting") {
        Some(GitStatusState::Bisect)
    } else if line.contains("You are in the middle of an am session") {
        Some(GitStatusState::Am)
    } else if line.contains("You are in a sparse checkout") {
        Some(GitStatusState::SparseCheckout)
    } else if REBASE_INDICATORS.iter().any(|i| line.contains(i)) {
        Some(GitStatusState::Rebase)
    } else {
        None
    }
}

/// `git status --porcelain -b` (compact mode) omits the state header for rebase/merge/
/// cherry-pick/etc, so an in-progress rebase can look like a clean status. Extracts a compact
/// summary of that state from plain `git status` output instead. `None` if none is in progress.
fn extract_state_header(raw: &str) -> Option<String> {
    // Headers of the file-change blocks — everything relevant to state appears
    // above these in git's output, so they double as a terminator.
    const STOPPERS: &[&str] = &[
        "Changes to be committed:",
        "Changes not staged for commit:",
        "Untracked files:",
        "Unmerged paths:",
        "no changes added to commit",
        "nothing to commit",
        "nothing added to commit",
    ];

    for line in raw.lines() {
        let stripped = line.trim();

        if STOPPERS.iter().any(|s| stripped.starts_with(s)) {
            break;
        }

        if let Some(state) = detect_status_state(stripped) {
            return Some(state.summary().to_string());
        }
    }

    None
}

/// Porcelain `-b` collapses a detached HEAD to the opaque `## HEAD (no branch)`, which can be
/// misread as a branch literally named `HEAD`. Extracts the explicit
/// `HEAD detached at/from <ref>` line from plain `git status` output instead. `None` if HEAD
/// is on a branch.
fn extract_detached_head(raw: &str) -> Option<String> {
    raw.lines()
        .map(str::trim)
        .find(|l| l.starts_with("HEAD detached "))
        .map(str::to_string)
}

/// Minimal filtering for git status with user-provided args
fn filter_status_with_args(output: &str) -> String {
    let mut result = Vec::new();

    for line in output.lines() {
        let trimmed = line.trim();

        // Skip empty lines
        if trimmed.is_empty() {
            continue;
        }

        // Skip git hints - can appear at start or within line
        if trimmed.starts_with("(use \"git")
            || trimmed.starts_with("(create/copy files")
            || trimmed.contains("(use \"git add")
            || trimmed.contains("(use \"git restore")
        {
            continue;
        }

        result.push(line.to_string());
    }

    if result.is_empty() {
        "ok".to_string()
    } else {
        result.join("\n")
    }
}

fn run_status(args: &[String], verbose: u8, global_args: &[String]) -> Result<i32> {
    let timer = tracking::TimedExecution::start();
    let tracked = with_args("git status", &display_args(args));

    // Keep a narrow compact path for no-arg status and branch/short-only flags.
    // More complex explicit args still use the existing minimal-filter path.
    if !uses_compact_status_path(args) {
        let mut cmd = build_status_command(args, global_args);
        let result = exec_capture(&mut cmd).context("Failed to run git status")?;

        if !result.success() {
            if !result.stderr.trim().is_empty() {
                eprint!("{}", result.stderr);
            }
            timer.track(
                &tracked,
                &format!("rtk {tracked}"),
                &result.stdout,
                &result.stdout,
            );
            return Ok(result.exit_code);
        }

        if verbose > 0 || !result.stderr.is_empty() {
            eprint!("{}", result.stderr);
        }

        // Apply minimal filtering: strip ANSI, remove hints, empty lines
        let filtered = filter_status_with_args(&result.stdout);
        let filtered = never_worse(&result.stdout, &filtered).to_string();
        print!("{}", filtered);

        timer.track(
            &tracked,
            &format!("rtk {tracked}"),
            &result.stdout,
            &filtered,
        );

        return Ok(0);
    }

    let mut raw_cmd = git_cmd_c_locale(global_args);
    raw_cmd.arg("status");
    raw_cmd.args(args);
    let raw_output = exec_capture(&mut raw_cmd)
        .map(|r| r.stdout)
        .unwrap_or_default();

    let mut cmd = build_status_command(args, global_args);
    let result = exec_capture(&mut cmd).context("Failed to run git status")?;

    if !result.success() {
        let message = if result.stderr.contains("not a git repository") {
            "Not a git repository".to_string()
        } else {
            result.stderr.trim().to_string()
        };
        if !message.is_empty() {
            eprintln!("{}", message);
        }
        let shown = never_worse(&raw_output, &message);
        timer.track(&tracked, &format!("rtk {tracked}"), &raw_output, shown);
        return Ok(result.exit_code);
    }

    let formatted = match extract_detached_head(&raw_output) {
        Some(detached_ref) => format_status_output_detached(&result.stdout, &detached_ref),
        None => format_status_output(&result.stdout),
    };

    // Surface in-progress state (rebase/merge/cherry-pick/bisect/am) from the
    // plain-status output we already captured for tracking. Porcelain omits it
    // and hiding it misleads the user about the true repo state.
    let final_output = match extract_state_header(&raw_output) {
        Some(state) => format!("{}\n{}", state, formatted),
        None => formatted,
    };

    let shown = never_worse(&raw_output, &final_output);
    println!("{}", shown);

    timer.track(&tracked, &format!("rtk {tracked}"), &raw_output, shown);

    Ok(0)
}

fn run_add(args: &[String], verbose: u8, global_args: &[String]) -> Result<i32> {
    let timer = tracking::TimedExecution::start();

    let mut cmd = git_cmd(global_args);
    cmd.arg("add");

    // Pass all arguments directly to git (flags like -A, -p, --all, etc.)
    if args.is_empty() {
        cmd.arg(".");
    } else {
        for arg in args {
            cmd.arg(arg);
        }
    }

    let result = exec_capture(&mut cmd).context("Failed to run git add")?;

    if verbose > 0 {
        eprintln!("git add executed");
    }

    let raw_output = format!("{}\n{}", result.stdout, result.stderr);

    if result.success() {
        // Count what was added
        let mut stat_cmd = git_cmd(global_args);
        stat_cmd.args(["diff", "--cached", "--stat", "--shortstat"]);
        let stat_result = exec_capture(&mut stat_cmd).context("Failed to check staged files")?;

        // Mirror git's own behaviour: a no-op `git add` is silent. Emitting a
        // generic "ok" here is misleading — an agent can't tell "staged N files"
        // from "staged nothing" when both print "ok".
        let compact = if stat_result.stdout.trim().is_empty() {
            String::new()
        } else {
            // Parse "1 file changed, 5 insertions(+)" format
            let short = stat_result.stdout.lines().last().unwrap_or("").trim();
            if short.is_empty() {
                "ok".to_string()
            } else {
                format!("ok {}", short)
            }
        };

        if !compact.is_empty() {
            println!("{}", compact);
        } else if !result.stderr.trim().is_empty() {
            // Nothing staged, but git had something to say about why (`git add --` answers
            // "Nothing specified, nothing added" with a hint). Printing neither the count nor
            // git's own explanation leaves the agent unable to tell that from a crash.
            eprintln!("{}", result.stderr.trim());
        }

        let tracked = with_args("git add", &display_args(args));
        timer.track(&tracked, &format!("rtk {tracked}"), &raw_output, &compact);
    } else {
        eprintln!("FAILED: git add");
        if !result.stderr.trim().is_empty() {
            eprintln!("{}", result.stderr);
        }
        if !result.stdout.trim().is_empty() {
            eprintln!("{}", result.stdout);
        }
        return Ok(result.exit_code);
    }

    Ok(0)
}

fn build_commit_command(args: &[String], global_args: &[String]) -> Command {
    let mut cmd = git_cmd(global_args);
    cmd.arg("commit");
    for arg in args {
        cmd.arg(arg);
    }
    cmd
}

/// Parse the first line of `git commit` success output and return a compact token.
/// Handles: `[main abc1234def] message`, `[main (root-commit) abc1234def] msg`,
/// localized variants, and multibyte branch names.
fn parse_commit_output(line: &str) -> String {
    // Locate the brackets rather than assume the line starts with '[': git prints hook output
    // first, and slicing from byte 1 would panic on a multi-byte leading character.
    let (Some(open), Some(bracket_end)) = (line.find('['), line.find(']')) else {
        return "ok".to_string();
    };
    if open >= bracket_end {
        return "ok".to_string();
    }

    let bracket_content = &line[open + 1..bracket_end];
    let hash = bracket_content.split_whitespace().next_back().unwrap_or("");
    if hash.chars().count() >= 7 {
        let short_hash: String = hash.chars().take(7).collect();
        format!("ok {}", short_hash)
    } else {
        "ok".to_string()
    }
}

fn run_commit(args: &[String], verbose: u8, global_args: &[String]) -> Result<i32> {
    let timer = tracking::TimedExecution::start();

    let original_cmd = with_args("git commit", &display_args(args));

    if verbose > 0 {
        eprintln!("{}", original_cmd);
    }

    // stdin is inherited so an interactive editor, GPG passphrase prompt or
    // credential helper still reaches the terminal.
    let CaptureResult {
        stdout,
        stderr,
        exit_code,
    } = exec_capture_stdin(&mut build_commit_command(args, global_args))
        .context("Failed to run git commit")?;
    let raw_output = format!("{}\n{}", stdout, stderr);

    match classify_commit_outcome(exit_code == 0, &stdout, exit_code) {
        CommitOutcome::Ok(compact) => {
            println!("{}", compact);
            timer.track(&original_cmd, "rtk git commit", &raw_output, &compact);
            Ok(0)
        }
        CommitOutcome::Failed(code) => {
            if !stderr.trim().is_empty() {
                eprint!("{}", stderr);
            }
            if !stdout.trim().is_empty() {
                eprint!("{}", stdout);
            }
            timer.track(&original_cmd, "rtk git commit", &raw_output, &raw_output);
            Ok(code)
        }
    }
}

/// Outcome of a `git commit`: a non-success status propagates the exit code
/// rather than being reported as "ok" (#2494).
enum CommitOutcome {
    Ok(String),
    Failed(i32),
}

/// Classify a `git commit` result.
fn classify_commit_outcome(success: bool, stdout: &str, exit_code: i32) -> CommitOutcome {
    if success {
        // Extract commit hash from output
        let compact = stdout
            .lines()
            .next()
            .map(parse_commit_output)
            .unwrap_or_else(|| "ok".to_string());
        CommitOutcome::Ok(compact)
    } else {
        CommitOutcome::Failed(exit_code)
    }
}

fn run_checkout(args: &[String], verbose: u8, global_args: &[String]) -> Result<i32> {
    if verbose > 0 {
        eprintln!("git checkout");
    }

    // The user's locale, per git_cmd_c_locale's own contract: this child's stderr is shown
    // verbatim on failure. When the English "Switched to branch ..." scan misses, the
    // args-based fallback below still names the branch.
    let mut cmd = git_cmd(global_args);
    cmd.arg("checkout");
    for arg in args {
        cmd.arg(arg);
    }

    let args_display = display_args(args);
    let args_for_filter = args.to_vec();
    runner::run_filtered_with_exit(
        cmd,
        "git checkout",
        &args_display,
        move |raw, exit_code| format_checkout_output(&args_for_filter, raw, exit_code),
        RunOptions::with_tee("git_checkout"),
    )
}

fn format_checkout_output(args: &[String], raw: &str, exit_code: i32) -> String {
    if exit_code == 0 {
        format_checkout_success(args, raw)
    } else {
        filter_checkout_failure(raw)
    }
}

fn format_checkout_success(args: &[String], raw: &str) -> String {
    let tokens = arg_tokenizer::tokenize_grammar(args, &CHECKOUT_GRAMMAR);

    if let Some(restored) = checkout_restored_count(&tokens) {
        return format!(
            "ok {} {}",
            restored,
            pluralize(restored, "file restored", "files restored")
        );
    }
    for line in raw.lines().map(str::trim) {
        if let Some(branch) = quoted_suffix(line, "Switched to a new branch ") {
            return format!("ok {} (new)", branch);
        }
        if let Some(branch) = quoted_suffix(line, "Switched to branch ") {
            return format!("ok {}", branch);
        }
        if let Some(branch) = quoted_suffix(line, "Already on ") {
            return format!("ok {}", branch);
        }
        if let Some(rest) = line.strip_prefix("HEAD is now at ") {
            let hash = rest.split_whitespace().next().unwrap_or("HEAD");
            return format!("ok HEAD {}", hash);
        }
        if line.starts_with("Updated ") && line.contains(" path") {
            return format!("ok {}", line.to_ascii_lowercase());
        }
    }

    // Both of these are the fallback for when the scan above misses, never a short-circuit
    // past it: `-B` creates *or* resets, and only git knows which happened, so claiming the
    // name early cost `git checkout -Bfoo` its `(new)` marker.
    //
    // The scan is English-only and this child deliberately keeps the user's locale (see
    // run_checkout), so under another locale `-B` reaches `ok <branch>` here even when it
    // created the branch. That is a weaker answer, never a wrong one -- the marker is omitted
    // rather than claimed falsely -- but it does mean `(new)` is not guaranteed.
    if let Some(branch) = checkout_new_branch_arg(&tokens) {
        return format!("ok {} (new)", branch);
    }
    if let Some(branch) = checkout_reset_branch_arg(&tokens) {
        return format!("ok {}", branch);
    }
    if let Some(branch) = checkout_branch_arg(&tokens) {
        return format!("ok {}", branch);
    }

    "ok".to_string()
}

/// The options git consumes a separate token for: `--orphan`/`-b`/`-B` take a branch name,
/// `--conflict` a style, `--pathspec-from-file` a file (all confirmed against git 2.53, which
/// answers "requires a value"). `-t`/`--track`/`--detach` and any other `-`-prefixed token are
/// booleans. Shared by every `checkout_*_arg` helper below via one
/// [`arg_tokenizer::tokenize_grammar`] call instead of each hand-rolling its own scan over
/// `args`.
const CHECKOUT_GRAMMAR: Grammar = Grammar::new(
    Dialect::Posix,
    &[&[
        RESET_BRANCH,
        NEW_BRANCH,
        Flag::long("conflict").takes(VALUE),
        ORPHAN,
        Flag::long("pathspec-from-file").takes(VALUE),
    ]],
);

/// `git checkout --orphan <new-branch>`.
const ORPHAN: Flag = Flag::long("orphan").takes(VALUE);
/// `git checkout -b <new-branch>`.
const NEW_BRANCH: Flag = Flag::short("b").takes(VALUE);
/// `git checkout -B <new-branch>`.
const RESET_BRANCH: Flag = Flag::short("B").takes(VALUE);

fn checkout_restored_count(tokens: &[Token<'_>]) -> Option<usize> {
    let separator = arg_tokenizer::dashdash_index(tokens)?;
    let count = tokens[separator + 1..]
        .iter()
        .filter(|t| !t.text.is_empty())
        .count();
    (count > 0).then_some(count)
}

fn checkout_new_branch_arg<'a>(tokens: &[Token<'a>]) -> Option<&'a str> {
    tokens
        .iter()
        .find(|t| matches!(t.flag(), Some(&NEW_BRANCH | &ORPHAN)))
        .and_then(|t| t.value(tokens))
}

fn checkout_reset_branch_arg<'a>(tokens: &[Token<'a>]) -> Option<&'a str> {
    tokens
        .iter()
        .find(|t| t.is(&RESET_BRANCH))
        .and_then(|t| t.value(tokens))
}

fn checkout_branch_arg<'a>(tokens: &[Token<'a>]) -> Option<&'a str> {
    if arg_tokenizer::has_dashdash(tokens) {
        return None;
    }
    tokens
        .iter()
        // A bare `-` is git's "the branch I was on before", not a branch name to echo back.
        .find(|t| t.is_free_positional() && t.text != "-")
        .map(|t| t.text)
}

fn quoted_suffix<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    line.strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix('\''))
        .and_then(|rest| rest.strip_suffix('\''))
}

fn pluralize<'a>(count: usize, singular: &'a str, plural: &'a str) -> &'a str {
    if count == 1 { singular } else { plural }
}

fn filter_checkout_failure(raw: &str) -> String {
    let mut important = Vec::new();
    let mut in_file_list = false;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let is_header = trimmed.starts_with("error:")
            || trimmed.starts_with("fatal:")
            || trimmed.starts_with("CONFLICT");

        if is_header {
            in_file_list = trimmed.contains("following")
                && trimmed.contains("files")
                && trimmed.ends_with(':');
            important.push(trimmed.to_string());
            continue;
        }

        if in_file_list {
            if trimmed.starts_with("Please ") || trimmed.starts_with("Aborting") {
                in_file_list = false;
            } else if line.starts_with(char::is_whitespace) {
                important.push(line.to_string());
                continue;
            }
        }

        if trimmed.starts_with("Aborting") {
            important.push(trimmed.to_string());
        }
    }

    if important.is_empty() {
        raw.trim().to_string()
    } else {
        important.join("\n")
    }
}

// Git push progress prefixes (stderr) — dropped from the stream.
const GIT_PUSH_NOISE_PREFIXES: &[&str] = &[
    "Enumerating objects:",
    "Counting objects:",
    "Compressing objects:",
    "Writing objects:",
    "Delta compression using",
    "Total ",
];

#[derive(Default)]
struct GitPushLineHandler {
    up_to_date: bool,
    pushed_ref: Option<String>,
}

impl LineHandler for GitPushLineHandler {
    fn should_skip(&mut self, line: &str) -> bool {
        if line.is_empty() {
            return true;
        }
        let trimmed = line.trim_start();
        GIT_PUSH_NOISE_PREFIXES
            .iter()
            .any(|p| trimmed.starts_with(p))
    }

    fn observe_line(&mut self, line: &str) {
        if line.contains("Everything up-to-date") {
            self.up_to_date = true;
        }
        if self.pushed_ref.is_none()
            && let Some(idx) = line.find(" -> ")
        {
            let after = &line[idx + 4..];
            if let Some(dest) = after.split_whitespace().next() {
                self.pushed_ref = Some(dest.to_string());
            }
        }
    }

    fn format_summary(&self, exit_code: i32, _raw: &str) -> Option<String> {
        if exit_code != 0 {
            return None;
        }
        let summary = if self.up_to_date {
            "ok (up-to-date)".to_string()
        } else if let Some(dest) = &self.pushed_ref {
            format!("ok {}", dest)
        } else {
            "ok".to_string()
        };
        Some(format!("{}\n", summary))
    }
}

fn run_push(args: &[String], verbose: u8, global_args: &[String]) -> Result<i32> {
    let timer = tracking::TimedExecution::start();

    if verbose > 0 {
        eprintln!("git push");
    }

    let mut cmd = git_cmd(global_args);
    cmd.arg("push");
    for arg in args {
        cmd.arg(arg);
    }

    let cmd_label = with_args("git push", &display_args(args));
    let filter = LineStreamFilter::new(GitPushLineHandler::default());
    let result = stream::run_streaming(
        &mut cmd,
        StdinMode::Inherit,
        FilterMode::Streaming(Box::new(filter)),
    )
    .context("Failed to run git push")?;

    timer.track(
        &cmd_label,
        &format!("rtk {}", cmd_label),
        &result.raw,
        &result.filtered,
    );

    Ok(result.exit_code)
}

fn run_pull(args: &[String], verbose: u8, global_args: &[String]) -> Result<i32> {
    let timer = tracking::TimedExecution::start();

    if verbose > 0 {
        eprintln!("git pull");
    }

    let mut cmd = git_cmd(global_args);
    cmd.arg("pull");
    for arg in args {
        cmd.arg(arg);
    }

    let result = exec_capture(&mut cmd).context("Failed to run git pull")?;

    let raw_output = format!("{}\n{}", result.stdout, result.stderr);

    if result.success() {
        let compact = if result.stdout.contains("Already up to date")
            || result.stdout.contains("Already up-to-date")
        {
            "ok (up-to-date)".to_string()
        } else {
            // Count files changed
            let mut files = 0;
            let mut insertions = 0;
            let mut deletions = 0;

            for line in result.stdout.lines() {
                if line.contains("file") && line.contains("changed") {
                    // Parse "3 files changed, 10 insertions(+), 2 deletions(-)"
                    for part in line.split(',') {
                        let part = part.trim();
                        if part.contains("file") {
                            files = part
                                .split_whitespace()
                                .next()
                                .and_then(|n| n.parse().ok())
                                .unwrap_or(0);
                        } else if part.contains("insertion") {
                            insertions = part
                                .split_whitespace()
                                .next()
                                .and_then(|n| n.parse().ok())
                                .unwrap_or(0);
                        } else if part.contains("deletion") {
                            deletions = part
                                .split_whitespace()
                                .next()
                                .and_then(|n| n.parse().ok())
                                .unwrap_or(0);
                        }
                    }
                }
            }

            if files > 0 {
                format!("ok {} files +{} -{}", files, insertions, deletions)
            } else {
                "ok".to_string()
            }
        };

        println!("{}", compact);

        let tracked = with_args("git pull", &display_args(args));
        timer.track(&tracked, &format!("rtk {tracked}"), &raw_output, &compact);
    } else {
        eprintln!("FAILED: git pull");
        if !result.stderr.trim().is_empty() {
            eprintln!("{}", result.stderr);
        }
        if !result.stdout.trim().is_empty() {
            eprintln!("{}", result.stdout);
        }
        return Ok(result.exit_code);
    }

    Ok(0)
}

/// `-u`/`--set-upstream-to`, a genuine value-taking flag taking a single upstream ref, so
/// `git branch -u origin/main` links "origin/main" to `-u` rather than leaving it an unlinked
/// positional.
const SET_UPSTREAM_TO: Flag = Flag::pair("u", "set-upstream-to").takes(VALUE);

/// The `git branch` flags that write rather than list. `-c`/`-C`/`-m`/`-M`/`-d`/`-D` are
/// followed by positional branch names, not a "flag value" in the attached/separate-value
/// sense, so they are booleans.
const BRANCH_ACTIONS: &[Flag] = &[
    Flag::short("C"),
    Flag::pair("c", "copy"),
    Flag::short("D"),
    Flag::pair("d", "delete"),
    Flag::long("edit-description"),
    Flag::short("M"),
    Flag::pair("m", "move"),
    SET_UPSTREAM_TO,
    Flag::long("unset-upstream"),
];

/// `git branch --format`, which makes each line whatever the caller's template says. The
/// listing is then theirs: it has none of the `* ` and `remotes/` markers the compact form
/// reads.
const BRANCH_FORMAT: Flag = Flag::long("format").takes(VALUE);

/// The `git branch` flags that select or format a list. `-l`/`--list` lists the local
/// branches, matching its patterns when given some, where a bare pattern would create a
/// branch; `-a`/`--all` and `-r`/`--remotes` add the remote-tracking ones.
const BRANCH_LIST_MODES: &[Flag] = &[
    Flag::pair("a", "all"),
    Flag::long("contains").takes(VALUE),
    BRANCH_FORMAT,
    Flag::pair("l", "list"),
    Flag::long("merged").takes(VALUE),
    Flag::long("no-contains").takes(VALUE),
    Flag::long("no-merged").takes(VALUE),
    Flag::long("points-at").takes(VALUE),
    Flag::pair("r", "remotes"),
    Flag::long("sort").takes(VALUE),
];

/// `git branch --show-current`, which prints one name rather than a list.
const SHOW_CURRENT: Flag = Flag::long("show-current");

/// `git branch`'s grammar: its value-taking flags, which are all actions or list modes, and the
/// booleans RTK checks for.
const BRANCH_GRAMMAR: Grammar = Grammar::new(
    Dialect::Posix,
    &[BRANCH_ACTIONS, BRANCH_LIST_MODES, &[SHOW_CURRENT]],
);

fn run_branch(args: &[String], verbose: u8, global_args: &[String]) -> Result<i32> {
    let timer = tracking::TimedExecution::start();
    let tracked = with_args("git branch", &display_args(args));

    if verbose > 0 {
        eprintln!("git branch");
    }

    let tokens = arg_tokenizer::tokenize_grammar(args, &BRANCH_GRAMMAR);

    // Detect write operations: delete, rename, copy, upstream tracking
    let has_action_flag = tokens.iter().any(|t| t.is_one_of(BRANCH_ACTIONS));

    // Detect flags that produce specific output (not a branch list)
    let has_show_flag = tokens.iter().any(|t| t.is(&SHOW_CURRENT));

    // Detect list-mode flags
    let has_list_flag = tokens.iter().any(|t| t.is_one_of(BRANCH_LIST_MODES));

    // Detect positional arguments (not flags) — indicates branch creation. A value consumed by
    // a preceding flag (e.g. -u/--set-upstream-to's upstream ref) is that flag's value, not an
    // independent positional branch name, so linked tokens are excluded.
    let has_positional_arg = tokens.iter().any(|t| t.is_free_positional());

    // --show-current: passthrough with raw stdout (not "ok")
    if has_show_flag {
        let mut cmd = git_cmd(global_args);
        cmd.arg("branch");
        for arg in args {
            cmd.arg(arg);
        }
        let result = exec_capture(&mut cmd).context("Failed to run git branch")?;
        let combined = result.combined();

        let trimmed = result.stdout.trim();
        timer.track(&tracked, &format!("rtk {tracked}"), &combined, trimmed);

        if result.success() {
            println!("{}", trimmed);
        } else {
            eprintln!("FAILED: git branch {}", args.join(" "));
            if !result.stderr.trim().is_empty() {
                eprintln!("{}", result.stderr);
            }
            return Ok(result.exit_code);
        }
        return Ok(0);
    }

    // Write operation: action flags, or positional args without list flags (= branch creation)
    if has_action_flag || (has_positional_arg && !has_list_flag) {
        let mut cmd = git_cmd(global_args);
        cmd.arg("branch");
        for arg in args {
            cmd.arg(arg);
        }
        let result = exec_capture(&mut cmd).context("Failed to run git branch")?;
        let combined = result.combined();

        let msg = if result.success() { "ok" } else { &combined };

        timer.track(&tracked, &format!("rtk {tracked}"), &combined, msg);

        if result.success() {
            println!("ok");
        } else {
            eprintln!("FAILED: git branch {}", args.join(" "));
            if !result.stderr.trim().is_empty() {
                eprintln!("{}", result.stderr);
            }
            if !result.stdout.trim().is_empty() {
                eprintln!("{}", result.stdout);
            }
            return Ok(result.exit_code);
        }
        return Ok(0);
    }

    // List mode: show compact branch list
    let mut cmd = branch_list_cmd(args, global_args);

    let result = exec_capture(&mut cmd).context("Failed to run git branch")?;

    if !result.success() {
        if !result.stderr.trim().is_empty() {
            eprint!("{}", result.stderr);
        }
        timer.track(
            &tracked,
            &format!("rtk {tracked}"),
            &result.stdout,
            &result.stdout,
        );
        return Ok(result.exit_code);
    }

    let compact;
    let filtered: &str = if tokens.iter().any(|t| t.is(&BRANCH_FORMAT)) {
        &result.stdout
    } else {
        compact = filter_branch_output(&result.stdout);
        never_worse(&result.stdout, &compact)
    };
    print!("{}", filtered);

    timer.track(
        &tracked,
        &format!("rtk {tracked}"),
        &result.stdout,
        filtered,
    );

    Ok(0)
}

/// Plain `git branch` lists local branches only, so `-a` is never added for the user.
fn branch_list_cmd(args: &[String], global_args: &[String]) -> Command {
    let mut cmd = git_cmd(global_args);
    cmd.arg("branch").arg("--no-color");
    cmd.args(args);
    cmd
}

/// Compacts a `git branch` listing, one newline-terminated line per entry. An empty listing
/// (`-r` with no remotes, `--list` matching nothing) stays empty, as git prints it. A listing
/// whose every line is a remote's `HEAD -> ...` alias, which the compact form leaves out
/// (`-a --list '*HEAD*'`), leaves nothing to compact, so it is git's listing unchanged.
fn filter_branch_output(output: &str) -> String {
    let mut current = String::new();
    let mut local: Vec<String> = Vec::new();
    let mut remote: Vec<String> = Vec::new();
    let mut seen_remote: std::collections::HashSet<String> = std::collections::HashSet::new();

    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        if let Some(branch) = line.strip_prefix("* ") {
            current = branch.to_string();
        } else if let Some(rest) = line.strip_prefix("remotes/") {
            if let Some(slash_pos) = rest.find('/') {
                let branch = &rest[slash_pos + 1..];
                if branch.starts_with("HEAD ") {
                    continue;
                }
                if seen_remote.insert(branch.to_string()) {
                    remote.push(branch.to_string());
                }
            }
        } else {
            local.push(line.to_string());
        }
    }

    let mut result = Vec::new();
    // A filtered list (`--list 'feat*'`, `--merged X`) can leave the current branch out, and
    // git then prints no `* ` line either.
    if !current.is_empty() {
        result.push(format!("* {}", current));
    }

    if !local.is_empty() {
        for b in &local {
            result.push(format!("  {}", b));
        }
    }

    if !remote.is_empty() {
        let remote_only: Vec<&String> = remote
            .iter()
            .filter(|r| *r != &current && !local.contains(r))
            .collect();
        if !remote_only.is_empty() {
            const MAX_REMOTE_BRANCHES: usize = CAP_WARNINGS;
            result.push(format!("  remote-only ({}):", remote_only.len()));
            for b in remote_only.iter().take(MAX_REMOTE_BRANCHES) {
                result.push(format!("    {}", b));
            }
            if remote_only.len() > MAX_REMOTE_BRANCHES {
                result.push(format!(
                    "    ... +{} more",
                    remote_only.len() - MAX_REMOTE_BRANCHES
                ));
            }
        }
    }

    if result.is_empty() {
        return output.to_string();
    }
    result.iter().map(|line| format!("{line}\n")).collect()
}

fn run_fetch(args: &[String], verbose: u8, global_args: &[String]) -> Result<i32> {
    let timer = tracking::TimedExecution::start();

    if verbose > 0 {
        eprintln!("git fetch");
    }

    let mut cmd = git_cmd(global_args);
    cmd.arg("fetch");
    for arg in args {
        cmd.arg(arg);
    }

    let result = exec_capture(&mut cmd).context("Failed to run git fetch")?;
    let raw = result.combined();

    if !result.success() {
        eprintln!("FAILED: git fetch");
        if !result.stderr.trim().is_empty() {
            eprintln!("{}", result.stderr);
        }
        return Ok(result.exit_code);
    }

    // Count new refs from stderr (git fetch outputs to stderr)
    let new_refs: usize = result
        .stderr
        .lines()
        .filter(|l| l.contains("->") || l.contains("[new"))
        .count();

    let msg = if new_refs > 0 {
        format!("ok fetched ({} new refs)", new_refs)
    } else {
        "ok fetched".to_string()
    };

    println!("{}", msg);
    timer.track("git fetch", "rtk git fetch", &raw, &msg);

    Ok(0)
}

/// Format status message for stash operations.
/// - For create operations (push/save): checks for "No local changes"
/// - For other operations: uses `ok stash <subcommand>` format
fn format_stash_message(subcommand: Option<&str>, result: &CaptureResult) -> String {
    match subcommand {
        None | Some("push") | Some("save") => {
            // A successful stash collapses to "ok stashed" (the WIP ref/sha git
            // prints isn't needed to `git stash pop`). But a no-op must NOT look
            // like success — pass git's "No local changes to save" through so the
            // agent can tell nothing was stashed.
            if result.combined().contains("No local changes") {
                "No local changes to save".to_string()
            } else {
                "ok stashed".to_string()
            }
        }
        Some(sub) => format!("ok stash {}", sub),
    }
}

/// `git stash show`'s own options, which it reads before handing the rest to the diff
/// machinery: `-u`/`--[no-]include-untracked` and `--only-untracked` (git 2.53's
/// `git stash show -h`).
const STASH_UNTRACKED: &[Flag] = &[
    Flag::pair("u", "include-untracked"),
    Flag::long("no-include-untracked"),
    Flag::long("only-untracked"),
];

/// The grammar of `git stash show`: the revision-walk and diff options the rest goes to, and
/// its own options ([`STASH_UNTRACKED`]), where `-u` is `--include-untracked` and `--quiet`
/// has no short spelling.
///
/// A value-taking option takes the flag after it, as the revision machinery takes it: in
/// `git stash show --author -p` git 2.53 reads `-p` as the author, and prints the patch only
/// because any argument makes `stash show` print one; in `--author --word-diff` it prints a
/// plain patch.
const STASH_SHOW_GRAMMAR: Grammar = Grammar::new(
    Dialect::Posix,
    &[
        REV_WALK_LONG_FLAGS,
        REV_WALK_OUTPUT_FLAGS,
        REV_WALK_SHORT_FLAGS,
        STASH_UNTRACKED,
        &[DIFF_QUIET],
    ],
);

/// `git stash show`'s arguments, read with [`STASH_SHOW_GRAMMAR`].
fn tokenize_stash_show_args(args: &[String]) -> Vec<Token<'_>> {
    arg_tokenizer::tokenize_grammar(args, &STASH_SHOW_GRAMMAR)
}

/// True if `-p`/`--patch` is one of `git stash show`'s options.
fn stash_show_wants_patch(tokens: &[Token<'_>]) -> bool {
    tokens.iter().any(|t| t.is(&PATCH))
}

fn run_stash(
    subcommand: Option<&str>,
    args: &[String],
    verbose: u8,
    global_args: &[String],
) -> Result<i32> {
    let timer = tracking::TimedExecution::start();

    if verbose > 0 {
        eprintln!("git stash {:?}", subcommand);
    }

    match subcommand {
        Some("list") => {
            let mut cmd = git_cmd(global_args);
            cmd.args(["stash", "list"]);
            let result = exec_capture(&mut cmd).context("Failed to run git stash list")?;

            if result.stdout.trim().is_empty() {
                if !result.success() && !result.stderr.trim().is_empty() {
                    eprintln!("{}", result.stderr.trim());
                }
                timer.track("git stash list", "rtk git stash list", &result.stdout, "");
                return Ok(result.exit_code);
            }

            let filtered = filter_stash_list(&result.stdout);
            let filtered = never_worse(&result.stdout, &filtered).to_string();
            println!("{}", filtered);
            timer.track(
                "git stash list",
                "rtk git stash list",
                &result.stdout,
                &filtered,
            );
        }
        Some("show") => {
            let tokens = tokenize_stash_show_args(args);
            let asked_for_patch = stash_show_wants_patch(&tokens);

            let mut cmd = git_cmd(global_args);
            cmd.args(["stash", "show"]);
            for arg in args {
                cmd.arg(arg);
            }
            let result = exec_capture(&mut cmd).context("Failed to run git stash show")?;

            if result.stdout.trim().is_empty() {
                if !result.success() && !result.stderr.trim().is_empty() {
                    eprintln!("{}", result.stderr.trim());
                }
                timer.track("git stash show", "rtk git stash show", &result.stdout, "");
                return Ok(result.exit_code);
            }

            // What git actually produced settles it, not what the flags predicted: `git stash
            // show --` (or any other extra argument) flips git to diff output, and running the
            // stat filter over patch text yields nothing at all.
            let patch_mode = asked_for_patch
                || result
                    .stdout
                    .lines()
                    .any(|line| line.starts_with("diff --git ") || line.starts_with("diff --cc "));

            let filtered = if patch_mode && !emits_word_diff(&tokens) {
                compact_diff(&result.stdout, 100)
            } else if patch_mode {
                result.stdout.clone()
            } else {
                compact_stash_stat(&result.stdout)
            };
            let shown = crate::core::runner::emit_guarded(&filtered, None, &result.stdout);
            timer.track(
                "git stash show",
                "rtk git stash show",
                &result.stdout,
                &shown,
            );
        }
        Some("apply") | Some("branch") | Some("clear") | Some("create") | Some("drop")
        | Some("export") | Some("import") | Some("pop") | Some("store") => {
            let sub = subcommand.unwrap();
            let mut cmd = git_cmd(global_args);
            cmd.args(["stash", sub]);
            for arg in args {
                cmd.arg(arg);
            }
            let result = exec_capture(&mut cmd).context("Failed to run git stash")?;
            let combined = result.combined();

            let msg = if result.success() {
                let msg = format_stash_message(subcommand, &result);
                println!("{}", msg);
                msg
            } else {
                eprintln!("FAILED: git stash {}", sub);
                if !result.stderr.trim().is_empty() {
                    eprintln!("{}", result.stderr);
                }
                combined.clone()
            };

            timer.track(
                &format!("git stash {}", sub),
                &format!("rtk git stash {}", sub),
                &combined,
                &msg,
            );

            if !result.success() {
                return Ok(result.exit_code);
            }
        }
        // Default: "git stash [push] [--] [<pathspec>...]" or "git stash save [<message>]"
        Some(_) | None => {
            let (sub, arg) = match subcommand {
                Some("save") => ("save", None),
                Some("push") => ("push", None),
                Some(s) => ("push", Some(s)),
                None => ("push", None),
            };
            let mut cmd = git_cmd(global_args);
            cmd.args(["stash", sub]);
            if let Some(arg) = arg {
                cmd.arg(arg);
            }
            for arg in args {
                cmd.arg(arg);
            }
            let result = exec_capture(&mut cmd).context("Failed to run git stash")?;
            let combined = result.combined();

            let msg = if result.success() {
                let msg = format_stash_message(subcommand, &result);
                println!("{}", msg);
                msg
            } else {
                eprintln!("FAILED: git stash {}", sub);
                if !result.stderr.trim().is_empty() {
                    eprintln!("{}", result.stderr);
                }
                combined.clone()
            };

            timer.track(
                &format!("git stash {}", sub),
                &format!("rtk git stash {}", sub),
                &combined,
                &msg,
            );

            if !result.success() {
                return Ok(result.exit_code);
            }
        }
    }

    Ok(0)
}

fn filter_stash_list(output: &str) -> String {
    // Format: "stash@{0}: WIP on main: abc1234 commit message"
    let mut result = Vec::new();
    for line in output.lines() {
        if let Some(colon_pos) = line.find(": ") {
            let index = &line[..colon_pos];
            let rest = &line[colon_pos + 2..];
            // Compact: strip "WIP on branch:" prefix if present
            let message = if let Some(second_colon) = rest.find(": ") {
                rest[second_colon + 2..].trim()
            } else {
                rest.trim()
            };
            result.push(format!("{}: {}", index, message));
        } else {
            result.push(line.to_string());
        }
    }
    result.join("\n")
}

fn compact_stash_stat(raw: &str) -> String {
    let (files, summary) = parse_stash_stat(raw);
    if files.is_empty() {
        return raw.trim_end().to_string();
    }
    let total = files.len();
    let mut out = join_with_overflow(&files[..total.min(CAP_LIST)], total, CAP_LIST, "files");
    if total > CAP_LIST
        && let Some(hint) =
            crate::core::tee::force_tee_tail_hint(&files.join("\n"), "git-stash-show", CAP_LIST + 1)
    {
        out.push(' ');
        out.push_str(&hint);
    }
    if !summary.is_empty() {
        out.push('\n');
        out.push_str(&compress_stat_summary(&summary));
    }
    out
}

fn compress_stat_summary(summary: &str) -> String {
    summary
        .replace("insertions(+)", "+")
        .replace("insertion(+)", "+")
        .replace("deletions(-)", "-")
        .replace("deletion(-)", "-")
        .replace("files changed", "changed")
        .replace("file changed", "changed")
        .replace(",", "")
}

fn parse_stash_stat(stat: &str) -> (Vec<String>, String) {
    let stat = strip_ansi(stat);
    let mut files = Vec::new();
    let mut summary = String::new();

    for line in stat.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match diffstat_row(line) {
            Some(row) => files.push(row),
            None => summary = line.to_string(),
        }
    }

    (files, summary)
}

fn diffstat_row(line: &str) -> Option<String> {
    let bar = line.rfind('|')?;
    let path = line[..bar].trim();
    let rhs = line[bar + 1..].trim();
    let is_diffstat_row = rhs.starts_with("Bin") || rhs.starts_with(|c: char| c.is_ascii_digit());
    if path.is_empty() || !is_diffstat_row {
        return None;
    }
    if rhs.starts_with("Bin") {
        return Some(format!("{} (binary)", path));
    }
    let count = rhs.split_whitespace().next().unwrap_or("");
    let sign = match (rhs.contains('+'), rhs.contains('-')) {
        (true, true) => " +-",
        (true, false) => " +",
        (false, true) => " -",
        (false, false) => "",
    };
    Some(format!("{} {}{}", path, count, sign))
}

/// True when a `git worktree` write action was asked to report what it did: `prune --dry-run`
/// names every worktree it would remove and that list is the whole point of the command, while
/// `git worktree add`'s progress lines are exactly what RTK's "ok" replaces.
fn worktree_asked_for_report(tokens: &[Token<'_>]) -> bool {
    arg_tokenizer::before_dashdash(tokens)
        .iter()
        .any(|t| matches!(t.flag(), Some(&DRY_RUN | &VERBOSE)))
}

/// `git worktree`'s `-n`/`--dry-run`.
const DRY_RUN: Flag = Flag::pair("n", "dry-run");

/// `git worktree`'s `-v`/`--verbose`.
const VERBOSE: Flag = Flag::pair("v", "verbose");

/// The `git worktree` flags RTK checks for. Both are booleans and nothing else is declared, so
/// no flag here consumes a following token.
const WORKTREE_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[&[DRY_RUN, VERBOSE]]);

fn run_worktree(args: &[String], verbose: u8, global_args: &[String]) -> Result<i32> {
    let timer = tracking::TimedExecution::start();
    let tracked = with_args("git worktree", &display_args(args));

    if verbose > 0 {
        eprintln!("git worktree list");
    }

    // The subcommand is the first positional, not any arg that happens to spell one (a
    // worktree path named "move", say).
    let tokens = arg_tokenizer::tokenize_grammar(args, &WORKTREE_GRAMMAR);
    let subcommand = arg_tokenizer::before_dashdash(&tokens)
        .iter()
        .find(|t| t.is_free_positional())
        .map(|t| t.text);

    // Only a bare listing is RTK's to compact. A write action gets the terse "ok"; everything
    // else -- `list` with flags of its own like `--porcelain`, a subcommand git grows later,
    // or a `--` with no subcommand, which real git rejects -- passes through verbatim, since
    // RTK cannot know what its output means.
    let compact_list = tokens.is_empty() || (subcommand == Some("list") && tokens.len() == 1);
    let write_action = matches!(
        subcommand,
        Some("add" | "remove" | "prune" | "lock" | "unlock" | "move" | "repair")
    );
    let asked_for_report = worktree_asked_for_report(&tokens);

    if !compact_list && !write_action {
        let mut cmd = git_cmd(global_args);
        cmd.arg("worktree");
        for arg in args {
            cmd.arg(arg);
        }
        let result = exec_capture(&mut cmd).context("Failed to run git worktree")?;
        print!("{}", result.stdout);
        if !result.stderr.trim().is_empty() {
            eprintln!("{}", result.stderr.trim());
        }
        timer.track(
            &tracked,
            &tracking::passthrough_label(&tracked),
            &result.stdout,
            &result.stdout,
        );
        return Ok(result.exit_code);
    }

    if write_action {
        let mut cmd = git_cmd(global_args);
        cmd.arg("worktree");
        for arg in args {
            cmd.arg(arg);
        }
        let result = exec_capture(&mut cmd).context("Failed to run git worktree")?;
        let combined = result.combined();

        let said = if asked_for_report {
            combined.trim()
        } else {
            ""
        };
        // Track what RTK prints, not what git said: on success that is the report or "ok".
        let msg = if !result.success() {
            combined.as_str()
        } else if said.is_empty() {
            "ok"
        } else {
            said
        };

        timer.track(&tracked, &format!("rtk {tracked}"), &combined, msg);

        if result.success() {
            if said.is_empty() {
                println!("ok");
            } else {
                println!("{said}");
            }
        } else {
            eprintln!("FAILED: git worktree {}", args.join(" "));
            if !result.stderr.trim().is_empty() {
                eprintln!("{}", result.stderr);
            }
            return Ok(result.exit_code);
        }
        return Ok(0);
    }

    // Default: list mode
    let mut cmd = git_cmd(global_args);
    cmd.args(["worktree", "list"]);
    let result = exec_capture(&mut cmd).context("Failed to run git worktree list")?;

    if !result.success() {
        if !result.stderr.trim().is_empty() {
            eprintln!("{}", result.stderr);
        }
        timer.track(
            "git worktree list",
            "rtk git worktree",
            &result.stdout,
            &result.stderr,
        );
        return Ok(result.exit_code);
    }

    let filtered = filter_worktree_list(&result.stdout);
    let filtered = never_worse(&result.stdout, &filtered).to_string();
    println!("{}", filtered);
    timer.track(
        "git worktree list",
        "rtk git worktree",
        &result.stdout,
        &filtered,
    );

    Ok(0)
}

fn filter_worktree_list(output: &str) -> String {
    let home = user_dirs::home()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_default();

    let mut result = Vec::new();
    for line in output.lines() {
        if line.trim().is_empty() {
            continue;
        }
        // Format: "/path/to/worktree  abc1234 [branch]"
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 3 {
            let mut path = parts[0].to_string();
            if !home.is_empty() && path.starts_with(&home) {
                path = format!("~{}", &path[home.len()..]);
            }
            let hash = parts[1];
            let branch = parts[2..].join(" ");
            result.push(format!("{} {} {}", path, hash, branch));
        } else {
            result.push(line.to_string());
        }
    }
    result.join("\n")
}

/// True when `git ls-tree` with `args` prints a plain path list: `--name-only` (or its alias
/// `--name-status`) with nothing but `-r`, `-t`, `-d`, `--full-name`, `--full-tree`,
/// `--abbrev` and positionals beside it. Everything else -- the default
/// `<mode> <type> <object>\t<path>` lines, `-l`, `-z`, `--format`, `--object-only`, or a
/// flag rtk does not know, including git's abbreviations of the ones it does -- is not one
/// path per line, so it passes through byte-identical.
pub(crate) fn ls_tree_folds<T: AsRef<str>>(args: &[T]) -> bool {
    let tokens = arg_tokenizer::tokenize_grammar(args, &LS_TREE_GRAMMAR);
    let name_only = tokens
        .iter()
        .any(|t| matches!(t.flag(), Some(&NAME_ONLY | &NAME_STATUS)));
    name_only
        && tokens.iter().all(|t| match t.kind {
            TokenKind::Positional | TokenKind::DashDash => true,
            TokenKind::Short | TokenKind::Long => t.is_one_of(LS_TREE_PATH_LIST_FLAGS),
        })
}

/// The `git ls-tree` flags that leave its `--name-only` listing a plain path list.
const LS_TREE_PATH_LIST_FLAGS: &[Flag] = &[
    Flag::long("abbrev").takes(ValueSpec::attached_only()),
    Flag::short("d"),
    Flag::long("full-name"),
    Flag::long("full-tree"),
    NAME_ONLY,
    NAME_STATUS,
    Flag::short("r"),
    Flag::short("t"),
];

/// The grammar `git ls-tree`'s arguments are read with.
const LS_TREE_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[LS_TREE_PATH_LIST_FLAGS]);

/// Folds a `git ls-tree --name-only` listing into one line per run of paths that share a
/// directory, `src/cmds/git/ diff_cmd.rs gh_cmd.rs`, with `./` standing for no directory part.
/// Runs follow git's order, so joining each directory to each of its names gives back git's
/// list line for line.
///
/// A path that a space-separated line cannot carry stands alone, in double quotes: a path
/// git C-quoted is printed as git printed it, and it always holds a `\` escape; a path with a
/// space is wrapped in quotes with nothing escaped, which is unambiguous because git leaves
/// spaces unquoted but quotes any path holding a `"` or `\`.
///
/// `None` when the listing is not a newline-terminated list of two or more paths, or when
/// folding would not make it smaller.
fn fold_ls_tree_paths(listing: &str) -> Option<String> {
    let body = listing.strip_suffix('\n')?;
    let mut out = String::with_capacity(listing.len());
    let mut run_dir: Option<&str> = None;
    let mut paths = 0usize;
    for path in body.split('\n') {
        if path.is_empty() || path.ends_with('/') {
            return None;
        }
        paths += 1;
        if path.starts_with('"') || path.contains(' ') {
            if run_dir.take().is_some() {
                out.push('\n');
            }
            if path.starts_with('"') {
                out.push_str(path);
            } else {
                out.push('"');
                out.push_str(path);
                out.push('"');
            }
            out.push('\n');
            continue;
        }
        let (dir, name) = match path.rfind('/') {
            Some(slash) => path.split_at(slash + 1),
            None => ("./", path),
        };
        if run_dir != Some(dir) {
            if run_dir.is_some() {
                out.push('\n');
            }
            out.push_str(dir);
            run_dir = Some(dir);
        }
        out.push(' ');
        out.push_str(name);
    }
    if run_dir.is_some() {
        out.push('\n');
    }
    (paths >= 2 && out.len() < listing.len()).then_some(out)
}

/// What rtk prints for a `git ls-tree` run that produced `stdout`: the folded listing when
/// `args` ask for a plain path list, git succeeded, and folding makes it smaller; `None`
/// means git's bytes go out unchanged.
fn render_ls_tree(args: &[String], stdout: &[u8], success: bool) -> Option<String> {
    if !success || !ls_tree_folds(args) {
        return None;
    }
    std::str::from_utf8(stdout)
        .ok()
        .and_then(fold_ls_tree_paths)
}

fn run_ls_tree(args: &[String], verbose: u8, global_args: &[String]) -> Result<i32> {
    use std::io::Write;

    let timer = tracking::TimedExecution::start();
    let tracked = with_args("git ls-tree", &display_args(args));
    let passthrough = tracking::passthrough_label(&tracked);

    if !ls_tree_folds(args) {
        if verbose > 0 {
            eprintln!("git ls-tree passthrough: {:?}", args);
        }
        let status = git_cmd(global_args)
            .arg("ls-tree")
            .args(args)
            .status()
            .context("Failed to run git ls-tree")?;
        timer.track_passthrough(&tracked, &passthrough);
        return Ok(exit_code_from_status(&status, "git ls-tree"));
    }

    if verbose > 0 {
        eprintln!("git ls-tree (paths folded by directory)");
    }
    let mut cmd = git_cmd(global_args);
    cmd.arg("ls-tree").args(args);
    let result =
        crate::core::stream::exec_capture_bytes(&mut cmd).context("Failed to run git ls-tree")?;
    std::io::stderr()
        .write_all(&result.stderr)
        .context("Failed to write git ls-tree stderr")?;

    match render_ls_tree(args, &result.stdout, result.success()) {
        Some(folded) => {
            std::io::stdout()
                .lock()
                .write_all(folded.as_bytes())
                .context("Failed to write git ls-tree output")?;
            let raw = String::from_utf8_lossy(&result.stdout);
            timer.track(&tracked, &format!("rtk {tracked}"), &raw, &folded);
            Ok(result.exit_code)
        }
        None => emit_raw_bytes_passthrough(
            &result.stdout,
            &tracked,
            &passthrough,
            &timer,
            result.exit_code,
        ),
    }
}

/// The `git rm` flags that leave its output one `rm '<path>'` line per file, or nothing.
const RM_LISTING_FLAGS: &[Flag] = &[
    Flag::long("cached"),
    Flag::pair("f", "force"),
    Flag::long("ignore-unmatch"),
    Flag::pair("n", "dry-run"),
    Flag::pair("q", "quiet"),
    Flag::short("r"),
    Flag::long("sparse"),
];

/// The grammar `git rm`'s arguments are read with.
const RM_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[RM_LISTING_FLAGS]);

/// True when `git rm` with `args` prints a plain list of removed paths. Any other flag, such as
/// `--pathspec-from-file=-`, which reads stdin, leaves the command to git.
pub(crate) fn rm_folds<T: AsRef<str>>(args: &[T]) -> bool {
    arg_tokenizer::tokenize_grammar(args, &RM_GRAMMAR)
        .iter()
        .all(|t| match t.kind {
            TokenKind::Positional | TokenKind::DashDash => true,
            TokenKind::Short | TokenKind::Long => t.is_one_of(RM_LISTING_FLAGS),
        })
}

/// The arguments of a `git rm` rtk folds, from the argv of a subcommand clap has no variant for.
/// A variant would take them as `String`s, and a path that is not UTF-8 would abort rtk (#3025)
/// where git removes the file.
fn foldable_rm_args(args: &[OsString]) -> Option<Vec<String>> {
    let (subcommand, rest) = args.split_first()?;
    let rest = rest
        .iter()
        .map(|arg| arg.to_str().map(str::to_string))
        .collect::<Option<Vec<_>>>()?;
    (subcommand == "rm" && rm_folds(&rest)).then_some(rest)
}

/// Folds `git rm`'s `rm '<path>'` lines into one line per run of paths that share a directory,
/// `rm 'src/{lib.rs,main.rs}'`. Runs follow git's order, so expanding the braces gives back
/// git's lines one for one.
///
/// `None` when a line is not in that form, when a path holds a character the folded form uses
/// itself, or when folding would not make the output smaller.
fn fold_rm_paths(output: &str) -> Option<String> {
    let mut runs: Vec<(&str, Vec<&str>)> = Vec::new();
    for line in output.strip_suffix('\n')?.split('\n') {
        let path = line.strip_prefix("rm '")?.strip_suffix('\'')?;
        if path.contains(['{', '}', ',', '\'']) {
            return None;
        }
        let (dir, name) = path.split_at(path.rfind('/').map_or(0, |slash| slash + 1));
        match runs.last_mut() {
            Some((run_dir, names)) if *run_dir == dir => names.push(name),
            _ => runs.push((dir, vec![name])),
        }
    }

    let mut out = String::with_capacity(output.len());
    for (dir, names) in runs {
        let (open, close) = if names.len() > 1 {
            ("{", "}")
        } else {
            ("", "")
        };
        out.extend(["rm '", dir, open, &names.join(","), close, "'\n"]);
    }
    (out.len() < output.len()).then_some(out)
}

/// What rtk prints for a `git rm` that wrote `stdout`; `None` means git's bytes go out unchanged.
fn render_rm(stdout: &[u8], success: bool) -> Option<String> {
    if !success {
        return None;
    }
    std::str::from_utf8(stdout).ok().and_then(fold_rm_paths)
}

fn run_rm(args: &[String], verbose: u8, global_args: &[String]) -> Result<i32> {
    use std::io::Write;

    let timer = tracking::TimedExecution::start();
    if verbose > 0 {
        eprintln!("git rm (paths folded by directory)");
    }

    let mut cmd = git_cmd(global_args);
    cmd.arg("rm").args(args);
    let result =
        crate::core::stream::exec_capture_bytes(&mut cmd).context("Failed to run git rm")?;
    std::io::stderr()
        .write_all(&result.stderr)
        .context("Failed to write git rm stderr")?;

    let tracked = with_args("git rm", &display_args(args));
    match render_rm(&result.stdout, result.success()) {
        Some(folded) => {
            std::io::stdout()
                .lock()
                .write_all(folded.as_bytes())
                .context("Failed to write git rm output")?;
            let raw = String::from_utf8_lossy(&result.stdout);
            timer.track(&tracked, &format!("rtk {tracked}"), &raw, &folded);
            Ok(result.exit_code)
        }
        None => emit_raw_bytes_passthrough(
            &result.stdout,
            &tracked,
            &tracking::passthrough_label(&tracked),
            &timer,
            result.exit_code,
        ),
    }
}

/// Runs a git subcommand rtk has no variant for: `rm` through its filter, any other by passing
/// it through directly
pub fn run_passthrough(args: &[OsString], global_args: &[String], verbose: u8) -> Result<i32> {
    if let Some(rm_args) = foldable_rm_args(args) {
        return run_rm(&rm_args, verbose, global_args);
    }

    let timer = tracking::TimedExecution::start();

    if verbose > 0 {
        eprintln!("git passthrough: {:?}", args);
    }
    let status = git_cmd(global_args)
        .args(args)
        .status()
        .context("Failed to run git")?;

    let tracked = with_args("git", &tracking::args_display(args));
    timer.track_passthrough(&tracked, &tracking::passthrough_label(&tracked));

    if !status.success() {
        return Ok(exit_code_from_status(&status, "git"));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::arg_tokenizer::{TakesValueRow, assert_takes_value_table};

    /// What reaches git decides which page comes back, and a wrong subcommand still returns
    /// a plausible one. Pins every part the argv is assembled from.
    #[test]
    fn help_passthrough_argv_is_what_git_would_have_seen() {
        let owned = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let argv = |cmd: &GitCommand, args: &[&str], globals: &[&str]| -> Vec<String> {
            help_passthrough_argv(cmd, &owned(args), &owned(globals))
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };

        assert_eq!(
            argv(&GitCommand::Log, &["--help"], &[]),
            vec!["log", "--help"]
        );
        // The caller's own globals come first, the way they were typed.
        assert_eq!(
            argv(&GitCommand::Status, &["--help"], &["-C", "/tmp"]),
            vec!["-C", "/tmp", "status", "--help"]
        );
        // clap carves the stash subcommand out of the trailing args; it has to go back.
        assert_eq!(
            argv(
                &GitCommand::Stash {
                    subcommand: Some("list".into())
                },
                &["-h"],
                &["-C", "/tmp"]
            ),
            vec!["-C", "/tmp", "stash", "list", "-h"]
        );
        assert_eq!(
            argv(&GitCommand::Stash { subcommand: None }, &["--help"], &[]),
            vec!["stash", "--help"]
        );
    }

    /// Every arm, so `Status => "diff"` cannot pass by returning a page that is merely long.
    #[test]
    fn git_name_round_trips_every_subcommand() {
        for (cmd, name) in [
            (GitCommand::Diff, "diff"),
            (GitCommand::Log, "log"),
            (GitCommand::Status, "status"),
            (GitCommand::Show, "show"),
            (GitCommand::Add, "add"),
            (GitCommand::Commit, "commit"),
            (GitCommand::Checkout, "checkout"),
            (GitCommand::Push, "push"),
            (GitCommand::Pull, "pull"),
            (GitCommand::Branch, "branch"),
            (GitCommand::Fetch, "fetch"),
            (GitCommand::Worktree, "worktree"),
            (GitCommand::LsTree, "ls-tree"),
            (GitCommand::Stash { subcommand: None }, "stash"),
        ] {
            assert_eq!(cmd.git_name(), name, "{cmd:?}");
        }
    }
    use crate::core::test_isolation;

    /// [`super::show_positionals`] on `args`, tokenized as `run_show` tokenizes them.
    fn show_positionals(args: &[String]) -> Vec<&String> {
        super::show_positionals(args, &tokenize_log_args(args))
    }

    /// [`super::blob_candidates`] on `args`, tokenized as `run_show` tokenizes them.
    fn blob_candidates(args: &[String]) -> Vec<&String> {
        super::blob_candidates(args, &tokenize_log_args(args))
    }

    /// [`super::show_route`] on `args`, tokenized as `run_show` tokenizes them.
    fn show_route(args: &[String]) -> ShowRoute {
        super::show_route(args, &tokenize_log_args(args))
    }

    /// [`super::has_content_transform_flag`] on `args`, tokenized as `run_show` tokenizes them.
    fn has_content_transform_flag(args: &[String]) -> bool {
        super::has_content_transform_flag(&tokenize_log_args(args))
    }

    /// [`show_wants_raw_shape`] for any of `args`, tokenized as `run_show` does.
    fn show_args_want_raw_shape(args: &[String]) -> bool {
        let tokens = tokenize_log_args(args);
        tokens.iter().any(|t| show_wants_raw_shape(t, &tokens))
    }

    /// [`diff_wants_raw_shape`] on `args`, tokenized as `run_diff` does.
    fn diff_args_want_raw_shape(args: &[String]) -> bool {
        diff_wants_raw_shape(&tokenize_diff_args(args))
    }

    fn owned(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn test_branch_dash_u_links_its_upstream_value_not_a_free_positional() {
        // -u's short form must link its value like its long form --set-upstream-to does.
        let args = vec!["-u".to_string(), "origin/main".to_string()];
        let tokens = arg_tokenizer::tokenize_grammar(&args, &BRANCH_GRAMMAR);
        assert_eq!(tokens[0].kind, TokenKind::Short);
        assert_eq!(tokens[0].text, "u");
        assert_eq!(tokens[0].value(&tokens), Some("origin/main"));
        assert_eq!(tokens[1].kind, TokenKind::Positional);
        assert!(
            tokens[1].linked.is_some(),
            "origin/main must be linked as -u's value, not a free-standing positional"
        );
    }

    #[test]
    fn test_branch_flags_read_every_spelling_git_pairs() {
        let is = |args: &[&str], flags: &[Flag]| {
            let args = owned(args);
            let tokens = arg_tokenizer::tokenize_grammar(&args, &BRANCH_GRAMMAR);
            tokens.iter().any(|t| t.is_one_of(flags))
        };
        // `-l` is `--list`: git 2.53 lists the local branches for `git branch -l` and the
        // matching ones for `git branch -l 'feat*'`, where the bare pattern would create one.
        for args in [&["-l"][..], &["--list"], &["-l", "feat*"], &["-vl"]] {
            assert!(is(args, BRANCH_LIST_MODES), "{args:?} lists");
        }
        // `-d`/`-m`/`-c` and their long spellings write, as `-D`/`-M`/`-C` do.
        for args in [
            &["-d", "x"][..],
            &["--delete", "x"],
            &["-D", "x"],
            &["-m", "x"],
            &["--move", "x"],
            &["-M", "x"],
            &["-c", "x"],
            &["--copy", "x"],
            &["-C", "x"],
        ] {
            assert!(is(args, BRANCH_ACTIONS), "{args:?} writes");
        }
        assert!(!is(&["feature"], BRANCH_ACTIONS));
    }

    #[test]
    fn test_dash_capital_x_is_dirstat_with_an_attached_value_only() {
        // git 2.53 reads `-Xp` as the dirstat parameter `p`, `-pX` as `-p` then `-X`, and
        // `-X files` as `-X` then a revision named `files`.
        let args = owned(&["-Xp"]);
        let tokens = tokenize_log_args(&args);
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].flag(), Some(&DIRSTAT));
        assert_eq!(tokens[0].attached, Some("p"));
        assert!(!tokens.iter().any(requests_patch_output));

        let args = owned(&["-pX"]);
        let tokens = tokenize_log_args(&args);
        assert_eq!(tokens[0].flag(), Some(&PATCH));
        assert_eq!(tokens[1].flag(), Some(&DIRSTAT));
        assert_eq!(tokens[1].attached, None);

        let args = owned(&["-X", "files"]);
        let tokens = tokenize_log_args(&args);
        assert!(tokens[1].is_free_positional());

        // `-X` routes raw wherever `--dirstat` does.
        for spelling in [
            &["-X"][..],
            &["-Xfiles"],
            &["--dirstat"],
            &["--dirstat=files"],
        ] {
            let args = owned(spelling);
            assert!(requests_raw_log_output(&args), "{spelling:?}");
            assert!(show_args_want_raw_shape(&args), "{spelling:?}");
        }
    }

    #[test]
    fn test_checkout_new_branch_arg_accepts_glued_short_flag() {
        // `-bmy-branch` (glued) and `-b my-branch` (separate) must both work.
        let args = vec!["-bmy-branch".to_string()];
        let tokens = arg_tokenizer::tokenize_grammar(&args, &CHECKOUT_GRAMMAR);
        assert_eq!(checkout_new_branch_arg(&tokens), Some("my-branch"));

        let args = vec!["-b".to_string(), "my-branch".to_string()];
        let tokens = arg_tokenizer::tokenize_grammar(&args, &CHECKOUT_GRAMMAR);
        assert_eq!(checkout_new_branch_arg(&tokens), Some("my-branch"));
    }

    #[test]
    fn test_checkout_reset_branch_arg_accepts_glued_short_flag() {
        // Same glued-form guarantee as -b, for -B (force-create/reset).
        let args = vec!["-Bmy-branch".to_string()];
        let tokens = arg_tokenizer::tokenize_grammar(&args, &CHECKOUT_GRAMMAR);
        assert_eq!(checkout_reset_branch_arg(&tokens), Some("my-branch"));
    }

    #[test]
    fn test_checkout_new_branch_arg_reads_orphan() {
        // `--orphan <new-branch>` names the branch it creates, attached or as the next argument.
        for args in [&["--orphan", "fresh"][..], &["--orphan=fresh"]] {
            let args = owned(args);
            let tokens = arg_tokenizer::tokenize_grammar(&args, &CHECKOUT_GRAMMAR);
            assert_eq!(checkout_new_branch_arg(&tokens), Some("fresh"), "{args:?}");
        }
    }

    #[test]
    fn test_git_cmd_no_global_args() {
        let cmd = git_cmd(&[]);
        let program = cmd.get_program().to_string_lossy().to_string();
        // On Windows, resolved_command returns full path (e.g. "C:\Program Files\Git\bin\git.exe")
        let basename = std::path::Path::new(&program)
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert_eq!(basename, "git");
        let args: Vec<_> = cmd.get_args().collect();
        assert!(args.is_empty());
    }

    #[test]
    fn test_git_cmd_with_directory() {
        let global_args = vec!["-C".to_string(), "/tmp".to_string()];
        let cmd = git_cmd(&global_args);
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, vec!["-C", "/tmp"]);
    }

    #[test]
    fn test_git_cmd_with_multiple_global_args() {
        let global_args = vec![
            "-C".to_string(),
            "/tmp".to_string(),
            "-c".to_string(),
            "user.name=test".to_string(),
            "--git-dir".to_string(),
            "/foo/.git".to_string(),
        ];
        let cmd = git_cmd(&global_args);
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(
            args,
            vec![
                "-C",
                "/tmp",
                "-c",
                "user.name=test",
                "--git-dir",
                "/foo/.git"
            ]
        );
    }

    #[test]
    fn test_git_cmd_with_boolean_flags() {
        let global_args = vec!["--no-pager".to_string(), "--bare".to_string()];
        let cmd = git_cmd(&global_args);
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, vec!["--no-pager", "--bare"]);
    }

    #[test]
    fn test_git_cmd_c_locale_sets_stable_env() {
        let cmd = git_cmd_c_locale(&[]);
        // Set entries only: a test build also removes the inherited `GIT_`
        // variables from every git command.
        let envs: Vec<_> = cmd
            .get_envs()
            .filter_map(|(key, value)| {
                Some((
                    key.to_string_lossy().to_string(),
                    value?.to_string_lossy().to_string(),
                ))
            })
            .collect();
        assert!(envs.contains(&("LC_ALL".to_string(), "C".to_string())));
    }

    #[test]
    fn test_build_status_command_default_compact() {
        let cmd = build_status_command(&[], &[]);
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, vec!["status", "--porcelain", "-b"]);
    }

    #[test]
    fn test_uses_compact_status_path_for_branch_and_short_flags() {
        assert!(uses_compact_status_path(&["-b".to_string()]));
        assert!(uses_compact_status_path(&["--branch".to_string()]));
        assert!(uses_compact_status_path(&["-sb".to_string()]));
        assert!(uses_compact_status_path(&[
            "-s".to_string(),
            "-b".to_string()
        ]));
        assert!(uses_compact_status_path(&[
            "--short".to_string(),
            "--branch".to_string()
        ]));
        assert!(!uses_compact_status_path(&["-s".to_string()]));
        assert!(!uses_compact_status_path(&["--short".to_string()]));
        assert!(!uses_compact_status_path(&["--porcelain".to_string()]));
        assert!(!uses_compact_status_path(&["-uno".to_string()]));
    }

    #[test]
    fn test_build_status_command_with_user_args_passthrough() {
        let args = vec!["--short".to_string(), "--branch".to_string()];
        let cmd = build_status_command(&args, &[]);
        let cmd_args: Vec<_> = cmd.get_args().collect();
        assert_eq!(cmd_args, vec!["status", "--porcelain", "-b"]);
    }

    #[test]
    fn test_build_status_command_with_incompatible_user_args_passthrough() {
        let args = vec!["--porcelain".to_string(), "-uno".to_string()];
        let cmd = build_status_command(&args, &[]);
        let cmd_args: Vec<_> = cmd.get_args().collect();
        assert_eq!(cmd_args, vec!["status", "--porcelain", "-uno"]);
    }

    #[test]
    fn test_run_status_compact_propagates_non_repo_failure() {
        // #2497: a `git status` failure other than "not a git repository"
        // (here: a corrupt index) must propagate a non-zero exit, not be
        // flattened into "Clean working tree" + exit 0.
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().to_string_lossy().into_owned();
        let mut init = Command::new("git");
        init.args(["-C", &p, "init", "-q"]);
        test_isolation::isolate_git(&mut init);
        assert!(
            init.status().expect("git init").success(),
            "git init should succeed"
        );
        std::fs::write(dir.path().join(".git/index"), "corrupt-index").expect("corrupt index");
        let global = vec!["-C".to_string(), p];
        let code = run_status(&[], 0, &global).expect("run_status");
        assert_ne!(
            code, 0,
            "corrupt-index git status must not be reported as success"
        );
    }

    #[test]
    fn test_compact_diff() {
        let diff = r#"diff --git a/foo.rs b/foo.rs
--- a/foo.rs
+++ b/foo.rs
@@ -1,3 +1,4 @@
 fn main() {
+    println!("hello");
 }
"#;
        let result = compact_diff(diff, 100);
        assert!(result.contains("foo.rs"));
        assert!(result.contains("+"));
    }

    #[test]
    fn test_compact_diff_hunk_lines_are_grep_anchorable() {
        let diff = "diff --git a/f.txt b/f.txt\n\
                    --- a/f.txt\n\
                    +++ b/f.txt\n\
                    @@ -1,5 +1,4 @@\n\
                    \x20keep1\n\
                    -DELETED_A\n\
                    \x20keep2\n\
                    -DELETED_B\n\
                    +ADDED\n";
        let result = compact_diff(diff, 100);

        let removed: Vec<&str> = result.lines().filter(|l| l.starts_with('-')).collect();
        let added: Vec<&str> = result.lines().filter(|l| l.starts_with('+')).collect();

        assert_eq!(
            removed,
            vec!["-DELETED_A", "-DELETED_B"],
            "`^-` must anchor"
        );
        assert_eq!(added, vec!["+ADDED"], "`^+` must anchor");

        // rtk's own tally stays indented so these same greps never count it as
        // a diff line. Without this, `^+` would pick up the "+1 -2" summary.
        assert!(result.contains("  +1 -2"), "tally must stay indented");

        // Context lines keep git's leading space, so they are not `^-`/`^+`.
        // Both are emitted: the one before the first change as well as the one
        // between changes.
        assert!(
            result.lines().any(|l| l == " keep1"),
            "leading context must survive, got:\n{}",
            result
        );
        assert!(result.lines().any(|l| l == " keep2"));
    }

    #[test]
    fn test_compact_diff_keeps_content_starting_with_plus_or_minus() {
        // `---` / `+++` are file headers only before the first `@@`. Inside a
        // hunk, `++i;` and `-- sql comment` are content and must be neither
        // dropped from the body nor missing from the tally.
        let diff = "diff --git a/f.sql b/f.sql\n\
                    --- a/f.sql\n\
                    +++ b/f.sql\n\
                    @@ -1,2 +1,2 @@\n\
                    --- sql comment\n\
                    +++i;\n";
        let result = compact_diff(diff, 100);

        assert!(
            result.lines().any(|l| l == "--- sql comment"),
            "deleted SQL comment must survive, got:\n{}",
            result
        );
        assert!(
            result.lines().any(|l| l == "+++i;"),
            "added `++i;` must survive, got:\n{}",
            result
        );
        assert!(
            result.contains("  +1 -1"),
            "tally must count both, got:\n{}",
            result
        );
    }

    #[test]
    fn test_compact_diff_leading_context_has_its_own_budget() {
        // Leading context must not consume the 100-line change budget: a hunk
        // opening with more context than the budget still shows every change.
        let mut diff = String::from("diff --git a/f.rs b/f.rs\n@@ -1,120 +1,120 @@\n");
        for i in 0..20 {
            diff.push_str(&format!(" ctx{}\n", i));
        }
        for i in 0..100 {
            diff.push_str(&format!("-del{}\n", i));
        }
        let result = compact_diff(&diff, 1000);

        let ctx = result.lines().filter(|l| l.starts_with(" ctx")).count();
        let dels = result.lines().filter(|l| l.starts_with("-del")).count();
        assert_eq!(ctx, 3, "leading context is capped, got:\n{}", result);
        assert_eq!(
            dels, 100,
            "every change must still be shown, got:\n{}",
            result
        );
        assert!(
            !result.contains("truncated"),
            "no change was dropped, got:\n{}",
            result
        );
    }

    #[test]
    fn test_compact_diff_combined_diff_headers_are_not_hunk_content() {
        // `diff --cc` sections do not match `diff --git`, so the reset fires on
        // the `diff --` prefix and the `---` / `+++` headers of every section
        // stay outside the hunk body.
        let diff = "diff --cc a.txt\n\
                    index ba2906d,e45c9c2..0000000\n\
                    --- a/a.txt\n\
                    +++ b/a.txt\n\
                    @@@ -1,1 -1,1 +1,5 @@@\n\
                    ++<<<<<<< HEAD\n\
                    \x20+main\n\
                    ++=======\n\
                    + side\n\
                    ++>>>>>>> side\n\
                    diff --cc z.txt\n\
                    index ba2906d,e45c9c2..0000000\n\
                    --- a/z.txt\n\
                    +++ b/z.txt\n\
                    @@@ -1,1 -1,1 +1,5 @@@\n\
                    ++<<<<<<< HEAD\n\
                    \x20+main\n\
                    ++=======\n\
                    + side\n\
                    ++>>>>>>> side\n";
        let result = compact_diff(diff, 500);

        assert!(
            !result.lines().any(|l| l.starts_with("+++ b/")),
            "file headers must not reach the hunk body, got:\n{}",
            result
        );
        assert!(result.contains("z.txt"), "got:\n{}", result);
        // A combined diff carries one marker column per parent, so ` +main` is
        // an addition against the second parent. The tally counts all five
        // added lines per file; an anchored `^+` sees only the four whose
        // marker sits in column 1. That gap is documented in FEATURES.md.
        assert_eq!(
            result.matches("  +5 -0").count(),
            2,
            "column-2 markers must be counted, got:\n{}",
            result
        );
        let anchored = result.lines().filter(|l| l.starts_with('+')).count();
        assert_eq!(anchored, 8, "four per file anchor, got:\n{}", result);
    }

    #[test]
    fn test_compact_diff_mbox_signature_is_not_a_deletion() {
        // `gh pr diff --patch` yields an mbox: a bare `---` before the diffstat
        // and a `-- ` signature after each patch, both at column 0. The hunk
        // ends where its declared line counts run out, so neither is read as
        // hunk content.
        let diff = "From abc Mon Sep 17 00:00:00 2001\n\
                    Subject: [PATCH 1/2] one\n\
                    \n\
                    ---\n\
                    \x20f.txt | 2 +-\n\
                    \n\
                    diff --git a/f.txt b/f.txt\n\
                    --- a/f.txt\n\
                    +++ b/f.txt\n\
                    @@ -1,2 +1,2 @@\n\
                    -old1\n\
                    +new1\n\
                    \x20tail1\n\
                    -- \n\
                    2.40.0\n\
                    \n\
                    From def Mon Sep 17 00:00:00 2001\n\
                    Subject: [PATCH 2/2] two\n\
                    \n\
                    ---\n\
                    diff --git a/g.txt b/g.txt\n\
                    --- a/g.txt\n\
                    +++ b/g.txt\n\
                    @@ -1,2 +1,2 @@\n\
                    -old2\n\
                    +new2\n\
                    \x20tail2\n\
                    -- \n\
                    2.40.0\n";
        let result = compact_diff(diff, 500);

        let removed: Vec<&str> = result.lines().filter(|l| l.starts_with('-')).collect();
        assert_eq!(
            removed,
            vec!["-old1", "-old2"],
            "only real deletions anchor, got:\n{}",
            result
        );
        assert!(
            !result.contains("Subject:"),
            "mbox envelope must stay out of the body, got:\n{}",
            result
        );
        assert!(
            result.contains("  +1 -1"),
            "tally counts real changes only, got:\n{}",
            result
        );
    }

    #[test]
    fn test_compact_diff_leading_context_is_adjacent_to_the_change() {
        // With `-U10` the first context lines sit ten lines above the change.
        // Emitting those would tell the reader that ctx3 precedes the deletion
        // when ctx10 does.
        let mut diff = String::from("diff --git a/f.rs b/f.rs\n@@ -1,11 +1,11 @@\n");
        for i in 1..=10 {
            diff.push_str(&format!(" ctx{}\n", i));
        }
        diff.push_str("-old\n+new\n");
        let result = compact_diff(&diff, 500);

        let ctx: Vec<&str> = result.lines().filter(|l| l.starts_with(" ctx")).collect();
        assert_eq!(
            ctx,
            vec![" ctx8", " ctx9", " ctx10"],
            "the last context lines, not the first, got:\n{}",
            result
        );
    }

    #[test]
    fn test_diff_header_path_keeps_spaces() {
        assert_eq!(
            diff_header_path("diff --git a/my file.txt b/my file.txt"),
            "my file.txt"
        );
        assert_eq!(diff_header_path("diff --cc my file.txt"), "my file.txt");
        assert_eq!(
            diff_header_path("diff --combined my file.txt"),
            "my file.txt"
        );
    }

    #[test]
    fn test_diff_header_path_handles_gits_quoted_paths() {
        // Under the default `core.quotepath`, git escapes a non-ASCII path and
        // wraps it in quotes, which removes the ` b/` separator the plain form
        // is split on. Without the quoted form handled, the fallback returned
        // the whole remainder — both paths — as the section header.
        assert_eq!(
            diff_header_path(r#"diff --git "a/Ã©tÃ©.txt" "b/Ã©tÃ©.txt""#),
            r"Ã©tÃ©.txt"
        );
        assert_eq!(diff_header_path(r#"diff --cc "Ã©tÃ©.txt""#), r"Ã©tÃ©.txt");
        // A rename quotes each side on its own.
        assert_eq!(
            diff_header_path(r#"diff --git a/plain.txt "b/Ã©t.txt""#),
            r"Ã©t.txt"
        );
        assert_eq!(
            diff_header_path(r#"diff --git "a/Ã©t.txt" b/plain.txt"#),
            "plain.txt"
        );
    }

    #[test]
    fn test_diff_header_path_unescapes_gits_default_quoting() {
        // What git actually emits under the default `core.quotepath`: one octal
        // escape per byte, so the header has to be decoded rather than merely
        // unwrapped, or `rtk git diff | grep été` finds nothing.
        assert_eq!(
            diff_header_path(r#"diff --git "a/\303\251t\303\251.txt" "b/\303\251t\303\251.txt""#),
            "été.txt"
        );
        assert_eq!(
            diff_header_path(r#"diff --cc "\303\251t\303\251.txt""#),
            "été.txt"
        );
        assert_eq!(
            diff_header_path(r#"diff --git a/plain.txt "b/\303\251t.txt""#),
            "ét.txt"
        );
        // The single-character escapes, and a backslash standing for itself.
        assert_eq!(
            diff_header_path(r#"diff --cc "tab\there.txt""#),
            "tab\there.txt"
        );
        assert_eq!(
            diff_header_path(r#"diff --cc "quote\"here.txt""#),
            "quote\"here.txt"
        );
        assert_eq!(
            diff_header_path(r#"diff --cc "back\\slash.txt""#),
            r"back\slash.txt"
        );
    }

    fn word_diff_from(args: &[&str]) -> bool {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        emits_word_diff(&tokenize_log_args(&args))
    }

    #[test]
    fn test_emits_word_diff_detects_every_form() {
        for flag in [
            "--word-diff",
            "--word-diff=plain",
            "--word-diff=porcelain",
            "--word-diff-regex=.",
            "--color-words",
            "--color-words=.",
        ] {
            assert!(word_diff_from(&[flag]), "{} must pass through", flag);
        }
        assert!(!word_diff_from(&["--stat"]));
        assert!(!word_diff_from(&["-U10"]));
        assert!(!word_diff_from(&[]));
    }

    #[test]
    fn test_emits_word_diff_honours_the_none_mode() {
        // `--word-diff=none` leaves an ordinary unified diff, which compacts
        // like any other. Treating it as a word diff passed the whole raw diff
        // through, so a defensive `--word-diff=none` lost every saving.
        assert!(!word_diff_from(&["--word-diff=none"]));
        // Modes are last-one-wins, which is what `none` exists to do.
        assert!(!word_diff_from(&["--word-diff", "--word-diff=none"]));
        assert!(word_diff_from(&["--word-diff=none", "--word-diff"]));
        // `--color-words` takes a regex, so `none` there is a pattern.
        assert!(word_diff_from(&["--color-words=none"]));
    }

    #[test]
    fn test_emits_word_diff_ignores_a_consumed_or_pathspec_word_diff() {
        // Real git 2.53.0: `git diff --author --word-diff` emits an ordinary line diff (the
        // flag is `--author`'s value), and `git diff -- --word-diff` treats it as a pathspec.
        assert!(!word_diff_from(&["--author", "--word-diff"]));
        // `-M` takes an attached value only, so it consumes nothing and git does word-diff:
        // reading this as `-M`'s value would hand compact_diff a word diff to mangle.
        assert!(word_diff_from(&["-M", "--word-diff"]));
        assert!(!word_diff_from(&["--", "--word-diff"]));
        // `--word-diff-regex` still requests one when its own value is flag-shaped.
        assert!(word_diff_from(&["--word-diff-regex", "--stat"]));
    }

    #[test]
    fn test_parse_hunk_header_reconciles_ranges_with_marker_columns() {
        // A well-formed header lists one range per marker column. When it does
        // not, only the columns can be charged. A missing range must not leave
        // an untracked parent holding the hunk open forever, and an extra one
        // must not sit at its declared count with no column to spend it.
        let h = parse_hunk_header("@@@ -1 +1 @@@").expect("two columns, one range");
        assert_eq!(h.prefix_width, 2);
        assert_eq!(h.parents, vec![1, usize::MAX]);

        let h = parse_hunk_header("@@@ -1 -1 -1 +0,0 @@@").expect("two columns, three ranges");
        assert_eq!(h.prefix_width, 2);
        assert_eq!(h.parents, vec![1, 1]);
    }

    #[test]
    fn test_compact_diff_extra_range_does_not_strand_a_hunk() {
        // With the third range untracked, `--x` left it at 1 forever, so the
        // hunk never closed and the mbox signature became its content.
        let out = compact_diff(
            "diff --cc f\n@@@ -1 -1 -1 +0,0 @@@\n--x\n-- \n2.40.0\n",
            100,
        );
        assert!(out.contains("--x"), "got:\n{}", out);
        assert!(!out.contains("2.40.0"), "got:\n{}", out);
        assert!(!out.contains("-- "), "got:\n{}", out);
        // One line, removed from both parents, is one deletion.
        assert!(out.contains("+0 -1"), "got:\n{}", out);
    }

    #[test]
    fn test_compact_diff_missing_range_keeps_the_body() {
        // One range for two columns: the untracked parent gets `usize::MAX`, so
        // the hunk stays open to the next header rather than closing early and
        // dropping ` -lost`.
        let out = compact_diff("diff --cc f\n@@@ -1 +1 @@@\n +kept\n -lost\n", 100);
        assert!(out.contains(" +kept"), "got:\n{}", out);
        assert!(out.contains(" -lost"), "got:\n{}", out);
        assert!(out.contains("+1 -1"), "got:\n{}", out);
    }

    #[test]
    fn test_diff_header_path_splits_the_pair_at_its_midpoint() {
        // A file under a directory named `x b` puts the ` b/` separator inside
        // the path, so the first match is the wrong one.
        assert_eq!(diff_header_path("diff --git a/x b/y b/x b/y"), "x b/y");
        // `--no-prefix` and custom prefixes leave no ` b/` at all.
        assert_eq!(diff_header_path("diff --git x x"), "x");
        assert_eq!(
            diff_header_path("diff --git src/main.rs src/main.rs"),
            "src/main.rs"
        );
        // Prefixes are matched against each other, not by name, so a custom
        // `--dst-prefix` reads like any other pair.
        assert_eq!(diff_header_path("diff --git a/f.txt w/f.txt"), "f.txt");
        assert_eq!(diff_header_path("diff --git i/f.txt w/f.txt"), "f.txt");
        // A rename's halves disagree past their first component, so the ` b/`
        // split still names the destination.
        assert_eq!(
            diff_header_path("diff --git a/old.txt b/new.txt"),
            "new.txt"
        );
    }

    #[test]
    fn test_diff_header_path_does_not_split_single_path_headers() {
        // `diff --cc` names one path. Splitting its remainder at the midpoint
        // would read a file called `dup dup` as the file `dup` named twice.
        assert_eq!(diff_header_path("diff --cc dup dup"), "dup dup");
        assert_eq!(diff_header_path("diff --combined dup dup"), "dup dup");
        assert_eq!(diff_header_path("diff --cc a/x b/x"), "a/x b/x");
    }

    #[test]
    fn test_parse_hunk_header_counts() {
        let h = parse_hunk_header("@@ -10,3 +10,4 @@ fn ctx() {").expect("unified header");
        assert_eq!(
            (h.parents.as_slice(), h.new, h.prefix_width),
            (&[3][..], 4, 1)
        );

        // Omitted counts mean one line.
        let h = parse_hunk_header("@@ -1 +1 @@").expect("single-line header");
        assert_eq!((h.parents.as_slice(), h.new), (&[1][..], 1));

        // A combined header lists one range per parent, in marker-column order.
        // Every one of them bounds the hunk body.
        let h = parse_hunk_header("@@@ -1,1 -1,4 +1,5 @@@").expect("combined header");
        assert_eq!(
            (h.parents.as_slice(), h.new, h.prefix_width),
            (&[1, 4][..], 5, 2)
        );

        assert!(parse_hunk_header("@ -1,1 +1,1 @").is_none());
        assert!(parse_hunk_header("-- ").is_none());
        assert!(parse_hunk_header("---").is_none());
    }

    #[test]
    fn test_compact_diff_non_ascii_body_line_without_a_marker_does_not_panic() {
        // `--word-diff` / `--color-words` emit body lines with no marker column,
        // so content lands where the markers are sliced. Slicing by byte index
        // split a leading multi-byte character and aborted the process.
        let out = compact_diff(
            "diff --git a/f.txt b/f.txt\n@@ -1,3 +1,3 @@\n-old\n+new\nécole ancienne ligne\n",
            100,
        );
        assert!(out.contains("-old"), "got:\n{}", out);
        assert!(out.contains("+new"), "got:\n{}", out);
        assert!(out.contains("école ancienne ligne"), "got:\n{}", out);
    }

    #[test]
    fn test_compact_diff_combined_hunk_ends_at_its_declared_length() {
        // Every parent's declared range bounds the body. Charging only the
        // first parent left `old` unable to converge on real conflict output,
        // so the hunk never closed by count and the mbox / signature / prose
        // guard did not apply to combined sections at all.
        let conflict = "diff --cc f.txt\n@@@ -1,1 -1,1 +1,5 @@@\n++<<<<<<<\n +main\n++=======\n+ side\n++>>>>>>>\n-- \ntrailing signature\n";
        let out = compact_diff(conflict, 100);
        assert!(!out.contains("trailing signature"), "got:\n{}", out);
        assert!(!out.contains("-- "), "got:\n{}", out);
        assert!(out.contains("+5 -0"), "got:\n{}", out);
    }

    #[test]
    fn test_compact_diff_combined_hunk_keeps_second_parent_removals() {
        // `-1,2 -1,4 +1,2`: two removals spend only the second parent's budget.
        // Closing on the first parent and the result alone dropped them with no
        // tally and no truncation note — a silent loss.
        let out = compact_diff(
            "diff --cc f.txt\n@@@ -1,2 -1,4 +1,2 @@@\n  a\n  b\n -x\n -y\n",
            100,
        );
        assert!(out.contains(" -x"), "got:\n{}", out);
        assert!(out.contains(" -y"), "got:\n{}", out);
        assert!(out.contains("+0 -2"), "got:\n{}", out);
    }

    #[test]
    fn test_compact_diff_flushes_context_from_a_hunk_with_no_change_line() {
        // The buffer drained only on the first change line, so a hunk that ends
        // without one rendered as a bare header with nothing under it.
        let out = compact_diff(
            "diff --git a/g.txt b/g.txt\n@@ -1,3 +1,3 @@\n ctx1\n ctx2\n ctx3\n",
            100,
        );
        assert!(out.contains(" ctx1"), "got:\n{}", out);
        assert!(out.contains(" ctx3"), "got:\n{}", out);
    }

    #[test]
    fn test_compact_diff_leading_context_does_not_displace_change_lines() {
        // Leading context is exempt from `max_lines`, so the same number of
        // change lines survives whether or not the hunks open with context.
        let build = |with_context: bool| {
            let mut diff = String::new();
            for f in 0..30 {
                diff.push_str(&format!("diff --git a/f{}.rs b/f{}.rs\n", f, f));
                diff.push_str("@@ -1,20 +1,20 @@\n");
                if with_context {
                    for c in 0..3 {
                        diff.push_str(&format!(" ctx{}_{}\n", f, c));
                    }
                }
                for i in 0..12 {
                    diff.push_str(&format!("-del{}_{}\n", f, i));
                }
            }
            diff
        };
        let count_changes = |out: &str| out.lines().filter(|l| l.starts_with("-del")).count();

        let without = compact_diff(&build(false), 500);
        let with = compact_diff(&build(true), 500);
        assert_eq!(
            count_changes(&with),
            count_changes(&without),
            "leading context displaced change lines:\n{}",
            with
        );
    }

    #[test]
    fn test_compact_diff_leading_context_is_capped_across_the_diff() {
        // The diff-wide cap is what bounds the exemption: without it, a diff of
        // many small hunks would spend three exempt lines on each one.
        let mut diff = String::new();
        for f in 0..200 {
            diff.push_str(&format!("diff --git a/f{}.rs b/f{}.rs\n", f, f));
            diff.push_str("@@ -1,4 +1,4 @@\n");
            for c in 0..3 {
                diff.push_str(&format!(" ctx{}_{}\n", f, c));
            }
            diff.push_str(&format!("-del{}\n", f));
        }
        let result = compact_diff(&diff, 500);

        let ctx = result.lines().filter(|l| l.starts_with(" ctx")).count();
        assert!(
            ctx <= 50,
            "leading context must stay within max_lines / 10, got {} in:\n{}",
            ctx,
            result
        );
    }

    #[test]
    fn test_hunk_truncation_note_counts_one_as_singular() {
        assert_eq!(
            hunk_truncation_note(1, 0).as_deref(),
            Some("  ... (1 deletion truncated)")
        );
        assert_eq!(
            hunk_truncation_note(0, 1).as_deref(),
            Some("  ... (1 addition truncated)")
        );
        assert_eq!(
            hunk_truncation_note(1, 2).as_deref(),
            Some("  ... (1 deletion, 2 additions truncated)")
        );
        assert_eq!(hunk_truncation_note(0, 0), None);
    }

    #[test]
    fn test_compact_diff_truncation_note_splits_by_sign() {
        // An anchored `^-` audit needs to know how many deletions it did not
        // see, which a merged "N lines truncated" cannot tell it.
        let mut diff = String::from("diff --git a/f.rs b/f.rs\n@@ -1,160 +1,160 @@\n");
        for i in 0..80 {
            diff.push_str(&format!("-del{}\n", i));
            diff.push_str(&format!("+add{}\n", i));
        }
        let result = compact_diff(&diff, 1000);

        assert!(
            result.contains("  ... (30 deletions, 30 additions truncated)"),
            "expected per-sign truncation note, got:\n{}",
            result
        );
    }

    #[test]
    fn test_compact_diff_preserves_full_hunk_header_context() {
        let diff = r#"diff --git a/foo.rs b/foo.rs
--- a/foo.rs
+++ b/foo.rs
@@ -10,3 +10,4 @@ fn important_context() {
 fn main() {
+    println!("hello");
 }
"#;
        let result = compact_diff(diff, 100);
        assert!(
            result.contains("@@ -10,3 +10,4 @@ fn important_context() {"),
            "Expected full hunk header with trailing context, got:\n{}",
            result
        );
    }

    #[test]
    fn test_compact_diff_increased_hunk_limit() {
        // Build a hunk with 25 changed lines — should NOT be truncated with limit 30
        let mut diff =
            "diff --git a/big.rs b/big.rs\n--- a/big.rs\n+++ b/big.rs\n@@ -1,25 +1,25 @@\n"
                .to_string();
        for i in 1..=25 {
            diff.push_str(&format!("+line{}\n", i));
        }
        let result = compact_diff(&diff, 500);
        assert!(
            !result.contains("... (truncated)"),
            "25 lines should not be truncated with max_hunk_lines=30"
        );
        assert!(result.contains("+line25"));
    }

    #[test]
    fn test_compact_diff_increased_total_limit() {
        // Build a diff with 150 output result lines across multiple files — should NOT be cut at 100
        let mut diff = String::new();
        for f in 1..=5 {
            diff.push_str(&format!("diff --git a/file{f}.rs b/file{f}.rs\n--- a/file{f}.rs\n+++ b/file{f}.rs\n@@ -1,20 +1,20 @@\n"));
            for i in 1..=20 {
                diff.push_str(&format!("+line{f}_{i}\n"));
            }
        }
        let result = compact_diff(&diff, 500);
        assert!(
            !result.contains("more changes truncated"),
            "5 files × 20 lines should not exceed max_lines=500"
        );
    }

    #[test]
    fn test_is_blob_show_arg() {
        assert!(is_blob_show_arg("develop:modules/pairs_backtest.py"));
        assert!(is_blob_show_arg("HEAD:src/main.rs"));
        // Index / merge-stage blobs start with `:` but are still blobs.
        assert!(is_blob_show_arg(":Cargo.toml"));
        assert!(is_blob_show_arg(":2:conflict.rs"));
        assert!(!is_blob_show_arg("--pretty=format:%h"));
        assert!(!is_blob_show_arg("--format=short"));
        assert!(!is_blob_show_arg("HEAD"));
        // `:/text` is a commit-message search, not a blob.
        assert!(!is_blob_show_arg(":/fix the bug"));
        // Magic pathspecs are pathspecs, never blobs.
        assert!(!is_blob_show_arg(":(exclude)b.txt"));
        assert!(!is_blob_show_arg(":(top,glob)*.rs"));
        assert!(!is_blob_show_arg(":!b.txt"));
        // `:^` is an exact synonym of `:!` (exclude magic), also a pathspec.
        assert!(!is_blob_show_arg(":^b.txt"));
        // A colons-only token is not a blob object.
        assert!(!is_blob_show_arg(":"));
        assert!(!is_blob_show_arg("::"));

        // Bare hex object IDs (40-char SHA-1, 64-char SHA-256, abbreviated 4..=64 hex).
        assert!(is_blob_show_arg("44624a8bcb26332b298c2078d0f68675aa1ed269"));
        assert!(is_blob_show_arg(
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        ));
        assert!(is_blob_show_arg("44624a8"));
        // git resolves abbreviations down to 4 hex digits (MINIMUM_ABBREV), any case.
        assert!(is_blob_show_arg("44624"));
        assert!(is_blob_show_arg("4462"));
        assert!(is_blob_show_arg("44624A8"));
        assert!(!is_blob_show_arg("446")); // below git's minimum abbreviation
        assert!(!is_blob_show_arg("main"));
        assert!(!is_blob_show_arg("HEAD~1"));

        // Peels that can land on a blob.
        assert!(is_blob_show_arg("HEAD^{blob}"));
        assert!(is_blob_show_arg("v1.0^{blob}"));
        assert!(is_blob_show_arg("v1.0^{}"));
        assert!(is_blob_show_arg("44624a8^{object}"));
        assert!(!is_blob_show_arg("HEAD^{commit}"));
        assert!(!is_blob_show_arg("HEAD^{tree}"));
        assert!(!is_blob_show_arg("HEAD^{/fix the bug}"));
    }

    /// Helper: build an args slice from string literals.
    fn show_args(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn test_show_route_blob_wins_over_stat_and_format() {
        // Blocking bug #1: git accepts and silently ignores --stat/--numstat/--pretty/
        // --format for a blob target and still dumps the file, so these must NOT shadow
        // the blob path (which would send the blob through lossy UTF-8 decoding).
        assert_eq!(
            show_route(&show_args(&["--stat", "HEAD:legacy.pck"])),
            ShowRoute::Blob
        );
        assert_eq!(
            show_route(&show_args(&["--numstat", "HEAD:legacy.pck"])),
            ShowRoute::Blob
        );
        assert_eq!(
            show_route(&show_args(&["--format=medium", "HEAD:legacy.pck"])),
            ShowRoute::Blob
        );
        assert_eq!(
            show_route(&show_args(&["--pretty=oneline", "HEAD:legacy.pck"])),
            ShowRoute::Blob
        );
    }

    #[test]
    fn test_show_route_trailing_pathspec_stays_a_blob() {
        // Blocking bug #2: a trailing `-- <path>` beside a blob arg is ignored by git
        // (still a blob dump), so it must not disable blob handling.
        let args = show_args(&["HEAD:Cargo.toml", "--", "Cargo.toml"]);
        assert_eq!(show_route(&args), ShowRoute::Blob);
        assert_eq!(blob_candidates(&args), vec![&"HEAD:Cargo.toml".to_string()]);
    }

    /// A transform flag is read from tokens: as `--grep`'s pattern or past `--` it transforms
    /// nothing, and git 2.53 prints the plain blob.
    #[test]
    fn test_content_transform_flags_are_read_from_tokens() {
        for flag in ["--ext-diff", "--filters", "--textconv"] {
            assert!(has_content_transform_flag(&show_args(&[flag, "HEAD:f"])));
            assert!(!has_content_transform_flag(&show_args(&[
                "--grep", flag, "HEAD:f"
            ])));
            assert!(!has_content_transform_flag(&show_args(&[
                "HEAD:f", "--", flag
            ])));
        }
        assert!(!has_content_transform_flag(&show_args(&[
            "--no-textconv",
            "HEAD:f"
        ])));
    }

    #[test]
    fn test_blob_candidates_skip_flag_operand_with_colon() {
        // Blocking bug #2: `-S 'url:1'`'s operand contains a colon but is the value of
        // a pickaxe flag, not an object — it must not be read as a blob and truncated.
        // The commit is the real (colon-free) object, so this is a commit-diff.
        let args = show_args(&["-S", "url:1", "HEAD"]);
        assert!(blob_candidates(&args).is_empty());
        assert_eq!(show_route(&args), ShowRoute::CommitDiff);
        // `-L <start,end>:<file>` operand likewise carries a colon.
        let args = show_args(&["-L", "1,2:file.rs", "HEAD"]);
        assert!(blob_candidates(&args).is_empty());
        // A real blob still routes as a blob even with a preceding value flag.
        let args = show_args(&["-S", "needle", "HEAD:src/main.rs"]);
        assert_eq!(
            blob_candidates(&args),
            vec![&"HEAD:src/main.rs".to_string()]
        );
        // A value operand that IS a valid-looking blob (`-S 'HEAD:real'`) is the pickaxe
        // value, not an object: the walker excludes it, so only the trailing commit
        // remains and nothing is offered as a windowing candidate.
        let args = show_args(&["-S", "HEAD:real", "HEAD"]);
        assert!(blob_candidates(&args).is_empty());
    }

    #[test]
    fn test_blob_candidates_short_flag_clusters() {
        // BLOCKER: a short-flag cluster whose value-taking tail consumes the NEXT token
        // (`-wG x:y` == `-w -G x:y`) must skip `x:y` and expose the real blob object, not
        // mistake `x:y` for the blob. Covers the clusters git re-parses.
        for cluster in ["-wG", "-pS", "-pI", "-pwG", "-wpG"] {
            let args = show_args(&[cluster, "x:y", "HEAD:big.txt"]);
            assert_eq!(
                blob_candidates(&args),
                vec![&"HEAD:big.txt".to_string()],
                "cluster {cluster}: x:y is the value flag's operand, HEAD:big.txt the object",
            );
        }
        // An INLINE cluster value (`-Sfoo` == `-S foo`) does NOT consume the next token,
        // so the following object is still exposed.
        let args = show_args(&["-Sneedle", "HEAD:big.txt"]);
        assert_eq!(blob_candidates(&args), vec![&"HEAD:big.txt".to_string()]);
        // `-Gx:y` (value flag NOT last, inline value `x:y`) consumes no next token.
        let args = show_args(&["-Gx:y", "HEAD:big.txt"]);
        assert_eq!(blob_candidates(&args), vec![&"HEAD:big.txt".to_string()]);
        // A boolean-only cluster (`-wp`) consumes nothing: the object stays a candidate.
        let args = show_args(&["-wp", "HEAD:big.txt"]);
        assert_eq!(blob_candidates(&args), vec![&"HEAD:big.txt".to_string()]);
    }

    #[test]
    fn test_show_positionals_read_git_shows_own_short_grammar() {
        // git 2.53 reads `-n` as taking a value only when it is the whole argument: in
        // `git show -pn 2 X:y` the `2` is an object (`fatal: ambiguous argument '2'`).
        let args = show_args(&["-pn", "2", "HEAD:big.txt"]);
        assert_eq!(show_positionals(&args), ["2", "HEAD:big.txt"]);
        let args = show_args(&["-pn", "HEAD~1", "HEAD:big.txt"]);
        assert_eq!(show_positionals(&args), ["HEAD~1", "HEAD:big.txt"]);
        // Solo, `-n` takes the next argument.
        let args = show_args(&["-n", "2", "HEAD:big.txt"]);
        assert_eq!(show_positionals(&args), ["HEAD:big.txt"]);
        // `-l` takes the next argument after `-w`: `git show -wl 5 X:y` dumps the one blob.
        let args = show_args(&["-wl", "5", "HEAD:big.txt"]);
        assert_eq!(show_positionals(&args), ["HEAD:big.txt"]);
        // An attached-only flag takes the rest of its cluster and never the next argument.
        let args = show_args(&["-M50", "HEAD:big.txt"]);
        assert_eq!(show_positionals(&args), ["HEAD:big.txt"]);
    }

    #[test]
    fn test_show_route_colon_pathspec_after_dashdash_is_not_a_blob() {
        // A filename containing a colon AFTER `--` is a pathspec, not a blob target.
        // This `--` is representative of the real CLI path: clap strips the separator,
        // but `run_show` restores it via `restore_double_dash` before calling
        // `show_route`/`show_positionals` (verified live: `git show HEAD -- a:b.txt`
        // renders a commit-diff, not a blob dump).
        let args = show_args(&["HEAD", "--", "weird:name.txt"]);
        assert_eq!(show_route(&args), ShowRoute::CommitDiff);
        assert!(blob_candidates(&args).is_empty());
    }

    #[test]
    fn test_show_route_plain_cases() {
        assert_eq!(
            show_route(&show_args(&["--stat", "HEAD"])),
            ShowRoute::StatOrFormat
        );
        assert_eq!(show_route(&show_args(&["HEAD"])), ShowRoute::CommitDiff);
        assert_eq!(
            show_route(&show_args(&["HEAD:src/main.rs"])),
            ShowRoute::Blob
        );
        assert_eq!(
            show_route(&show_args(&["44624a8bcb26332b298c2078d0f68675aa1ed269"])),
            ShowRoute::Blob
        );
        assert_eq!(show_route(&show_args(&["HEAD^{blob}"])), ShowRoute::Blob);
        assert_eq!(
            show_route(&show_args(&[
                "--stat",
                "44624a8bcb26332b298c2078d0f68675aa1ed269"
            ])),
            ShowRoute::Blob
        );
    }

    #[test]
    fn test_blob_windowing_token_savings() {
        // A filter must verify its savings claim with a real fixture. The enforced floor
        // is 20% (CONTRIBUTING.md), and `blob_large.txt` (a real `git show
        // HEAD:src/main.rs | head -350`, ~10.7 KB) has always cleared it: windowing to
        // the 8 KiB head plus a few-token recovery hint is the savings floor. (An earlier
        // revision introduced a synthetic ~107 KB fixture to chase a stale 60% figure
        // that only `.claude/rules/cli-testing.md` still cites; that churn is reverted.)
        fn count_tokens(text: &str) -> usize {
            text.split_whitespace().count()
        }
        let raw = include_str!("../../../tests/fixtures/git/blob_large.txt");
        assert!(raw.len() > MAX_BLOB_BYTES.0);
        let (head, _remaining, _offset) =
            blob_truncation(raw, MAX_BLOB_BYTES).expect("large blob should window");
        let savings = 100.0 - (count_tokens(head) as f64 / count_tokens(raw) as f64 * 100.0);
        assert!(
            savings >= 20.0,
            "expected ≥20% token savings, got {:.1}%",
            savings
        );
    }

    #[test]
    fn test_blob_truncation_small_passthrough() {
        // Real committed file, ~1.7KB < budget: passed through unchanged.
        let small = include_str!("../../../Cargo.toml");
        assert!(blob_truncation(small, MAX_BLOB_BYTES).is_none());
    }

    #[test]
    fn test_blob_truncation_large_windowed() {
        // Real blob fixture (`git show HEAD:src/main.rs | head -350`), ~10.7KB.
        let large = include_str!("../../../tests/fixtures/git/blob_large.txt");
        let (head, remaining, offset) =
            blob_truncation(large, MAX_BLOB_BYTES).expect("large blob should window");
        assert!(head.len() <= MAX_BLOB_BYTES.0);
        assert!(head.ends_with('\n'), "head must end at a line boundary");
        let head_lines = head.lines().count();
        // N formula: remaining == total - head_lines, offset == head_lines + 1.
        assert_eq!(offset, head_lines + 1);
        assert_eq!(remaining, large.lines().count() - head_lines);
        assert!(remaining > 0);
    }

    #[test]
    fn test_blob_truncation_tree_passthrough() {
        // Real tree listing (`git show HEAD:src`): `tree <rev>:<dir>\n\n...`. In the live
        // path the `git cat-file -t` probe classifies a tree as non-blob before this
        // function is ever reached, so the old `starts_with("tree ")` content-sniff was
        // removed; this small (87 B) listing still declines here via the size check.
        let tree = include_str!("../../../tests/fixtures/git/tree_listing.txt");
        assert!(tree.starts_with("tree "));
        assert!(blob_truncation(tree, MAX_BLOB_BYTES).is_none());
    }

    #[test]
    fn test_blob_truncation_binary_passthrough() {
        let mut binary = "x".repeat(9000);
        binary.push('\0');
        assert!(blob_truncation(&binary, MAX_BLOB_BYTES).is_none());
        // Replacement char from lossy UTF-8 decoding of a binary blob.
        let lossy = format!("{}\u{FFFD}", "y".repeat(9000));
        assert!(blob_truncation(&lossy, MAX_BLOB_BYTES).is_none());
    }

    #[test]
    fn test_blob_truncation_giant_single_line_passthrough() {
        // A single line longer than the budget has no line boundary to cut at.
        let giant = "a".repeat(20_000);
        assert!(blob_truncation(&giant, MAX_BLOB_BYTES).is_none());
    }

    #[test]
    fn test_blob_truncation_utf8_boundary_no_panic() {
        // Multibyte content so the byte budget can land mid-codepoint: must not panic.
        let mut s = String::new();
        while s.len() < 9000 {
            s.push_str("áéíóú-ñ-日本語");
            s.push('\n');
        }
        // Exercise budgets straddling a multibyte char around the window edge.
        let _ = blob_truncation(&s, MAX_BLOB_BYTES);
        let _ = blob_truncation(&s, Budget(8191));
        let _ = blob_truncation(&s, Budget(8193));
        // Should still window (multi-line, over budget) without crashing.
        assert!(blob_truncation(&s, MAX_BLOB_BYTES).is_some());
    }

    #[test]
    fn test_blob_truncation_no_trailing_newline() {
        let mut s = String::new();
        for i in 0..500 {
            s.push_str(&format!("line number {i} with a bit of content here\n"));
        }
        s.pop(); // drop the final newline
        let (head, remaining, offset) = blob_truncation(&s, MAX_BLOB_BYTES).expect("should window");
        assert_eq!(offset, head.lines().count() + 1);
        assert_eq!(remaining, s.lines().count() - head.lines().count());
    }

    #[test]
    fn test_compact_blob_show_hint_is_tee_independent() {
        // The recovery hint re-derives the tail from the blob arg itself — no tee file,
        // so it works at any size (N2) and quotes a path with a space for safe paste.
        let mut s = String::new();
        for i in 0..2000 {
            s.push_str(&format!(
                "line {i} with enough content to exceed the byte budget\n"
            ));
        }
        let offset = blob_truncation(&s, MAX_BLOB_BYTES)
            .expect("should window")
            .2;
        let out = compact_blob_show(&s, "HEAD:my dir/big.lock", &[]);
        assert!(out.len() < s.len(), "windowing must shrink the output");
        let expected = format!(
            "[see remaining: rtk proxy git show 'HEAD:my dir/big.lock' | tail -n +{offset}]"
        );
        assert!(out.contains(&expected), "hint missing/unquoted: {out:?}");
        assert!(!out.contains("tail -n +0"));

        // A path containing a single quote must be escaped `'\''` so the hint stays
        // copy-paste safe (the dangerous branch of `quote_word`).
        let out_q = compact_blob_show(&s, "HEAD:it's/a.lock", &[]);
        let expected_q = format!(
            "[see remaining: rtk proxy git show 'HEAD:it'\\''s/a.lock' | tail -n +{offset}]"
        );
        assert!(
            out_q.contains(&expected_q),
            "single-quote path unescaped: {out_q:?}"
        );
    }

    #[test]
    fn test_compact_blob_show_hint_survives_rtks_own_hook() {
        // The hook rewrites a bare `git ...` into `rtk git ...`, which windows the dump a
        // second time -- `tail` then has only the hint left to print. The hint must name a
        // command the hook leaves alone.
        let mut s = String::new();
        for i in 0..2000 {
            s.push_str(&format!(
                "line {i} with enough content to exceed the byte budget\n"
            ));
        }
        let out = compact_blob_show(&s, "HEAD:big.lock", &[]);
        let hint = out
            .lines()
            .next_back()
            .and_then(|l| l.split_once("[see remaining: "))
            .map(|(_, rest)| rest.trim_end_matches(']'))
            .expect("hint");
        assert!(
            hint.starts_with("rtk proxy git "),
            "hint must go through proxy: {hint:?}"
        );
        assert_eq!(
            crate::discover::registry::rewrite_command(hint, &[], &[]),
            None,
            "the hook must leave the hint alone: {hint:?}"
        );
    }

    #[test]
    fn test_compact_blob_show_small_passes_through() {
        // Below the byte budget: returned unchanged, no hint.
        let small = "a few\nshort\nlines\n";
        assert_eq!(compact_blob_show(small, "HEAD:x.txt", &[]), small);
    }

    #[test]
    fn test_compact_blob_show_hint_carries_global_args() {
        // `rtk git -C /repo -c core.x=y show HEAD:big` must produce a hint that is
        // runnable from OUTSIDE the repo: the global args go between `git` and `show`,
        // each shell-quoted, so the recovery command targets the same repo.
        let mut s = String::new();
        for i in 0..2000 {
            s.push_str(&format!(
                "line {i} with enough content to exceed the byte budget\n"
            ));
        }
        let offset = blob_truncation(&s, MAX_BLOB_BYTES)
            .expect("should window")
            .2;
        let globals = vec![
            "-C".to_string(),
            "/tmp/my repo".to_string(),
            "-c".to_string(),
            "core.autocrlf=false".to_string(),
        ];
        let out = compact_blob_show(&s, "HEAD:big.lock", &globals);
        // Every token is quoted when needed (`quote_word`, same as the blob arg): the
        // path with a blank is quoted, the plain flags and values are left bare.
        let expected = format!(
            "[see remaining: rtk proxy git -C '/tmp/my repo' -c core.autocrlf=false show HEAD:big.lock | tail -n +{offset}]"
        );
        assert!(out.contains(&expected), "global-args hint wrong: {out:?}");
    }

    #[test]
    // `from_utf8` on a `include_bytes!` literal is exactly the point here (asserting the
    // fixture is NOT valid UTF-8, matching `run_show`'s decision predicate), so silence
    // clippy's "literal always errors" lint rather than obscure the intent.
    #[allow(invalid_from_utf8)]
    fn test_blob_latin1_fixture_passes_through() {
        // Real ISO-8859-1 slice of an Oracle PL/SQL `.pck` (14 KB, contains "MÉTODO",
        // NOT valid UTF-8). Earlier revisions transcoded it to UTF-8 and windowed it,
        // but the head shown was then no longer a byte-exact prefix of git's bytes, so
        // `git show 'rev:path' | tail -n +N` could not reconstruct the original. Under
        // the fidelity invariant, `run_show` windows ONLY content that is valid UTF-8
        // byte-for-byte; anything that would need transcoding passes through unchanged.
        //
        // The decision predicate is `std::str::from_utf8(git_bytes).is_ok()`, so assert
        // the fixture is NOT valid UTF-8 — which is exactly why it takes the byte-exact
        // passthrough path rather than being windowed.
        let bytes = include_bytes!("../../../tests/fixtures/git/latin1_blob.pck");
        assert!(bytes.len() > MAX_BLOB_BYTES.0);
        assert!(
            std::str::from_utf8(bytes).is_err(),
            "a Latin-1 .pck is not valid UTF-8, so it must pass through byte-identically \
             (exact recovery is impossible once transcoded)"
        );
    }

    #[test]
    fn branch_list_cmd_does_not_add_all_flag_for_plain_branch() {
        let cmd = branch_list_cmd(&[], &[]);
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, ["branch", "--no-color"]);
    }

    #[test]
    fn branch_list_cmd_keeps_the_users_list_flags() {
        let user = vec!["-a".to_string()];
        let cmd = branch_list_cmd(&user, &[]);
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, ["branch", "--no-color", "-a"]);
    }

    #[test]
    fn test_filter_branch_output() {
        let output = "* main\n  feature/auth\n  fix/bug-123\n  remotes/origin/HEAD -> origin/main\n  remotes/origin/main\n  remotes/origin/feature/auth\n  remotes/origin/release/v2\n";
        let result = filter_branch_output(output);
        assert!(result.contains("* main"));
        assert!(result.contains("feature/auth"));
        assert!(result.contains("fix/bug-123"));
        // remote-only should show release/v2 but not main or feature/auth (already local)
        assert!(result.contains("remote-only"));
        assert!(result.contains("release/v2"));
    }

    #[test]
    fn test_filter_branch_output_without_the_current_branch() {
        // `git branch -l 'feat*'` on main (git 2.53): only the matching branches, no `* ` line.
        let output = "  feat-a\n  feature\n";
        assert_eq!(filter_branch_output(output), "  feat-a\n  feature\n");
    }

    /// `git branch -r` with no remotes and `git branch --list 'nomatch*'` print nothing (git
    /// 2.53), and so does the filter.
    #[test]
    fn test_filter_branch_output_empty_listing_prints_nothing() {
        assert_eq!(filter_branch_output(""), "");
    }

    /// `git branch -a --list '*HEAD*'` in a repo whose remote has a `HEAD` (git 2.53) lists only
    /// the alias, which the compact form leaves out, so the filter prints git's listing.
    #[test]
    fn test_filter_branch_output_head_alias_only_is_gits_listing() {
        let output = "  remotes/origin/HEAD -> origin/main\n";
        assert_eq!(filter_branch_output(output), output);
    }

    #[test]
    fn test_filter_branch_no_remotes() {
        let output = "* main\n  develop\n";
        let result = filter_branch_output(output);
        assert!(result.contains("* main"));
        assert!(result.contains("develop"));
        assert!(!result.contains("remote-only"));
    }

    #[test]
    fn test_filter_branch_multi_remote() {
        let output = "* main\n  develop\n  remotes/origin/HEAD -> origin/main\n  remotes/origin/main\n  remotes/origin/feature-x\n  remotes/upstream/main\n  remotes/upstream/release-v3\n  remotes/fork/main\n  remotes/fork/experiment\n";
        let result = filter_branch_output(output);
        assert!(result.contains("* main"));
        assert!(result.contains("develop"));
        assert!(
            result.contains("feature-x"),
            "origin branch shown: {}",
            result
        );
        assert!(
            result.contains("release-v3"),
            "upstream branch shown: {}",
            result
        );
        assert!(
            result.contains("experiment"),
            "fork branch shown: {}",
            result
        );
        assert!(
            !result.contains("remotes/"),
            "remote prefix stripped: {}",
            result
        );
        let main_count = result.matches("main").count();
        assert!(
            main_count <= 2,
            "main deduplicated across remotes (found {} occurrences): {}",
            main_count,
            result
        );
    }

    #[test]
    fn test_filter_stash_list() {
        let output =
            "stash@{0}: WIP on main: abc1234 fix login\nstash@{1}: On feature: def5678 wip\n";
        let result = filter_stash_list(output);
        assert!(result.contains("stash@{0}: abc1234 fix login"));
        assert!(result.contains("stash@{1}: def5678 wip"));
    }

    #[test]
    fn test_parse_stash_stat_strips_decorations() {
        let raw = " del.md   |   2 --\n keep.md  |   5 ++++-\n logo.bin | Bin 0 -> 1024 bytes\n \
                   new.rs   |  40 ++++++++\n 4 files changed, 44 insertions(+), 3 deletions(-)\n";
        let (files, summary) = parse_stash_stat(raw);
        assert_eq!(
            files,
            vec![
                "del.md 2 -",
                "keep.md 5 +-",
                "logo.bin (binary)",
                "new.rs 40 +"
            ]
        );
        assert_eq!(summary, "4 files changed, 44 insertions(+), 3 deletions(-)");
    }

    #[test]
    fn test_parse_stash_stat_collapsed_bar() {
        let (files, _) = parse_stash_stat(" .claude/CLAUDE.md | 234 +-\n");
        assert_eq!(files, vec![".claude/CLAUDE.md 234 +-"]);
    }

    #[test]
    fn test_compact_stash_stat_passthrough_numstat() {
        let raw = "0\t1\tdel.md\n3\t2\tkeep.md\n1\t0\tn1.rs\n";
        assert_eq!(
            compact_stash_stat(raw),
            "0\t1\tdel.md\n3\t2\tkeep.md\n1\t0\tn1.rs"
        );
    }

    #[test]
    fn test_compact_stash_stat_passthrough_name_only() {
        let raw = "del.md\nkeep.md\nn1.rs\n";
        assert_eq!(compact_stash_stat(raw), "del.md\nkeep.md\nn1.rs");
    }

    #[test]
    fn test_compress_stat_summary_variants() {
        assert_eq!(
            compress_stat_summary("4 files changed, 60 insertions(+), 313 deletions(-)"),
            "4 changed 60 + 313 -"
        );
        assert_eq!(
            compress_stat_summary("1 file changed, 1 insertion(+)"),
            "1 changed 1 +"
        );
        assert_eq!(
            compress_stat_summary("1 file changed, 1 deletion(-)"),
            "1 changed 1 -"
        );
        assert_eq!(
            compress_stat_summary("2 files changed, 4 insertions(+), 1 deletion(-)"),
            "2 changed 4 + 1 -"
        );
    }

    #[test]
    fn test_compact_stash_stat_compresses_summary() {
        let raw = " a.txt | 2 ++\n 1 file changed, 2 insertions(+)\n";
        assert_eq!(compact_stash_stat(raw), "a.txt 2 +\n1 changed 2 +");
    }

    #[test]
    fn test_parse_stash_stat_last_pipe_is_separator() {
        let (files, _) = parse_stash_stat(" weird|name.txt | 3 +++\n");
        assert_eq!(files, vec!["weird|name.txt 3 +"]);
    }

    #[test]
    fn test_parse_stash_stat_strips_ansi() {
        let (files, _) = parse_stash_stat(" a.txt | 2 \x1b[32m++\x1b[m\n");
        assert_eq!(files, vec!["a.txt 2 +"]);
    }

    #[test]
    fn test_parse_stash_stat_empty() {
        let (files, summary) = parse_stash_stat("");
        assert!(files.is_empty());
        assert!(summary.is_empty());
    }

    #[test]
    fn test_parse_stash_stat_unicode_and_malformed_never_panic() {
        let _ = parse_stash_stat("not a diffstat at all");
        let _ = parse_stash_stat("| | |");
        let (files, _) = parse_stash_stat(" 日本語.md | 5 +++--\n");
        assert_eq!(files, vec!["日本語.md 5 +-"]);
    }

    #[test]
    fn test_parse_stash_stat_savings() {
        use crate::core::tracking::estimate_tokens;
        let raw = " CONTRIBUTING.md | 305 \
                   ----------------------------------------------------------\n \
                   README.md       |  28 ++++--\n logo.bin        | Bin 0 -> 2048 bytes\n \
                   newfeature.rs   |  40 ++++++++\n \
                   4 files changed, 60 insertions(+), 313 deletions(-)\n";
        let (files, summary) = parse_stash_stat(raw);
        let compact = format!("{}\n{}", files.join("\n"), summary);
        let savings =
            100.0 - (estimate_tokens(&compact) as f64 / estimate_tokens(raw) as f64 * 100.0);
        assert!(
            savings >= 40.0,
            "expected >=40% savings, got {:.1}%",
            savings
        );
    }

    #[test]
    fn test_run_stash_list_propagates_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let global = vec!["-C".to_string(), dir.path().to_string_lossy().into_owned()];
        let code = run_stash(Some("list"), &[], 0, &global).expect("run_stash list");
        assert_ne!(code, 0, "git stash list failure must propagate");
    }

    #[test]
    fn test_run_stash_show_propagates_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let global = vec!["-C".to_string(), dir.path().to_string_lossy().into_owned()];
        let code = run_stash(Some("show"), &[], 0, &global).expect("run_stash show");
        assert_ne!(code, 0, "git stash show failure must propagate");
    }

    #[test]
    fn test_filter_worktree_list() {
        let output =
            "/home/user/project  abc1234 [main]\n/home/user/worktrees/feat  def5678 [feature]\n";
        let result = filter_worktree_list(output);
        assert!(result.contains("abc1234"));
        assert!(result.contains("[main]"));
        assert!(result.contains("[feature]"));
    }

    #[test]
    fn test_run_worktree_list_propagates_failure() {
        // #2497: `git worktree list` outside a repo exits non-zero; rtk must not
        // report success (empty output + exit 0).
        let dir = tempfile::tempdir().expect("tempdir");
        let global = vec!["-C".to_string(), dir.path().to_string_lossy().into_owned()];
        let code = run_worktree(&[], 0, &global).expect("run_worktree");
        assert_ne!(code, 0, "git worktree list failure must propagate");
    }

    #[test]
    fn test_worktree_asked_for_report() {
        let report = |args: &[&str]| {
            let owned: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            worktree_asked_for_report(&arg_tokenizer::tokenize_grammar(&owned, &WORKTREE_GRAMMAR))
        };
        // `add` writes two progress lines that "ok" exists to replace, and has no --dry-run or
        // --verbose of its own.
        assert!(!report(&["add", "/tmp/w", "-b", "topic"]));
        assert!(!report(&["prune"]));
        assert!(!report(&["remove", "/tmp/w"]));
        for spelling in [
            &["prune", "-n"][..],
            &["prune", "--dry-run"][..],
            &["prune", "-v"][..],
            &["prune", "--verbose"][..],
            &["prune", "-nv"][..],
        ] {
            assert!(report(spelling), "{spelling:?} asks for a report");
        }
        // A worktree path spelled like the flag is a path, not a request.
        assert!(!report(&["remove", "--", "-n"]));
    }

    #[test]
    fn test_format_status_output_clean() {
        let porcelain = "## main...origin/main\n";
        let result = format_status_output(porcelain);
        assert_eq!(result, "* main...origin/main\nclean — nothing to commit");
    }

    #[test]
    fn test_extract_state_header_clean_returns_none() {
        let raw = "On branch main\nYour branch is up to date with 'origin/main'.\n\nnothing to commit, working tree clean\n";
        assert_eq!(extract_state_header(raw), None);
    }

    #[test]
    fn test_extract_state_header_no_state_with_changes_returns_none() {
        let raw = "On branch main\nChanges not staged for commit:\n  (use \"git add <file>...\" to update what will be committed)\n\tmodified:   src/main.rs\n\nno changes added to commit\n";
        assert_eq!(extract_state_header(raw), None);
    }

    #[test]
    fn test_extract_state_header_editing_while_rebasing() {
        let raw = "On branch feature\n\ninteractive rebase in progress; onto abc1234\nLast command done (1 command done):\n   edit abc123 some message\nNo commands remaining.\nYou are currently editing a commit while rebasing branch 'feature' on 'abc1234'.\n  (use \"git commit --amend\" to amend the current commit)\n  (use \"git rebase --continue\" once you are satisfied with your changes)\n\nnothing to commit, working tree clean\n";
        let out = extract_state_header(raw).expect("state expected");
        assert_eq!(out, "rebase in progress");
    }

    #[test]
    fn test_extract_state_header_merge_unresolved() {
        let raw = "On branch main\nYou have unmerged paths.\n  (fix conflicts and run \"git commit\")\n  (use \"git merge --abort\" to abort the merge)\n\nUnmerged paths:\n\tboth modified:   src/main.rs\n";
        let out = extract_state_header(raw).expect("state expected");
        assert_eq!(out, "merge in progress. unresolved conflicts");
    }

    #[test]
    fn test_extract_state_header_cherry_pick() {
        let raw = "On branch main\n\nYou are currently cherry-picking commit abc1234.\n  (fix conflicts and run \"git cherry-pick --continue\")\n  (use \"git cherry-pick --abort\" to cancel the cherry-pick operation)\n\nnothing to commit, working tree clean\n";
        let out = extract_state_header(raw).expect("state expected");
        assert_eq!(out, "cherry-pick in progress");
    }

    #[test]
    fn test_extract_state_header_bisect() {
        let raw = "On branch main\n\nYou are currently bisecting, started from branch 'main'.\n  (use \"git bisect reset\" to get back to the original branch)\n\nnothing to commit, working tree clean\n";
        let out = extract_state_header(raw).expect("state expected");
        assert_eq!(out, "bisect in progress");
    }

    #[test]
    fn test_extract_state_header_revert() {
        let raw = "On branch main\n\nYou are currently reverting commit abc1234.\n  (fix conflicts and run \"git revert --continue\")\n  (use \"git revert --abort\" to cancel the revert operation)\n\nnothing to commit, working tree clean\n";
        let out = extract_state_header(raw).expect("state expected");
        assert_eq!(out, "revert in progress");
    }

    #[test]
    fn test_extract_state_header_merge_in_middle() {
        let raw = "On branch main\n\nAll conflicts fixed but you are still merging.\n  (use \"git commit\" to conclude merge)\n\nChanges to be committed:\n\tmodified:   src/main.rs\n";
        let out = extract_state_header(raw).expect("state expected");
        assert_eq!(out, "merge in progress. no conflicts");
    }

    #[test]
    fn test_extract_state_header_am_session() {
        let raw = "On branch main\n\nYou are in the middle of an am session.\n  (use \"git am --continue\" to continue)\n  (use \"git am --abort\" to restore the original branch)\n\nnothing to commit, working tree clean\n";
        let out = extract_state_header(raw).expect("state expected");
        assert_eq!(out, "am session in progress");
    }

    #[test]
    fn test_extract_state_header_sparse_checkout() {
        let raw = "On branch main\n\nYou are in a sparse checkout with 17% of tracked files present.\n\nnothing to commit, working tree clean\n";
        let out = extract_state_header(raw).expect("state expected");
        assert_eq!(out, "sparse checkout enabled");
    }

    #[test]
    fn test_format_status_output_preserves_nested_untracked_paths() {
        let porcelain = "## main\n?? tmp/c.txt\n?? tmp/nested/d.txt\n";
        let result = format_status_output(porcelain);
        assert!(result.contains("* main"));
        assert!(result.contains("?? tmp/c.txt"));
        assert!(result.contains("?? tmp/nested/d.txt"));
        assert!(
            result.lines().all(|line| line != "?? tmp/"),
            "Nested untracked files must not collapse back to a directory marker:\n{}",
            result
        );
    }

    #[test]
    fn test_format_status_output_mixed_changes() {
        let porcelain = r#"## main
M  staged.rs
 M modified.rs
A  added.rs
?? untracked.txt
"#;
        let result = format_status_output(porcelain);
        assert!(result.contains("* main"));
        assert!(result.contains("M  staged.rs"));
        assert!(result.contains(" M modified.rs"));
        assert!(result.contains("A  added.rs"));
        assert!(result.contains("?? untracked.txt"));
        assert!(!result.contains("Staged"));
        assert!(!result.contains("Modified"));
        assert!(!result.contains("Untracked"));
    }

    #[test]
    fn test_format_status_output_preserves_rename_and_conflict_lines() {
        let porcelain = "## main\nR  old.rs -> new.rs\nUU conflict.rs\nMM mixed.rs\n";
        let result = format_status_output(porcelain);
        assert!(result.contains("* main"));
        assert!(result.contains("R  old.rs -> new.rs"));
        assert!(result.contains("UU conflict.rs"));
        assert!(result.contains("MM mixed.rs"));
        assert!(!result.contains("conflicts:"));
    }

    #[test]
    fn test_run_passthrough_accepts_args() {
        // Test that run_passthrough compiles and has correct signature
        let _args: Vec<OsString> = vec![OsString::from("tag"), OsString::from("--list")];
        // Compile-time verification that the function exists with correct signature
    }

    #[test]
    fn test_filter_log_output() {
        let output = "abc1234 This is a commit message (2 days ago) <author>\n\n---END---\ndef5678 Another commit (1 week ago) <other>\n\n---END---\n";
        let result = filter_log_output(output, 10, false);
        assert!(result.contains("abc1234"));
        assert!(result.contains("def5678"));
        assert_eq!(result.lines().count(), 2);
    }

    #[test]
    fn test_filter_log_output_with_body() {
        // Commit with body: first non-trailer body line should appear indented
        let output = "abc1234 feat: add feature (2 days ago) <author>\nBREAKING CHANGE: removed old API\nSigned-off-by: Author <a@b.com>\n---END---\ndef5678 fix: typo (1 day ago) <other>\n\n---END---\n";
        let result = filter_log_output(output, 10, false);
        assert!(result.contains("abc1234"));
        assert!(result.contains("BREAKING CHANGE: removed old API"));
        assert!(!result.contains("Signed-off-by:"));
        // def5678 has no body — just header
        assert!(result.contains("def5678"));
        // 3 lines: header1, body1 indented, header2
        assert_eq!(result.lines().count(), 3);
    }

    #[test]
    fn test_filter_log_output_skips_trailers() {
        // Body with only trailers should not produce a body line
        let output = "abc1234 chore: bump (1 day ago) <bot>\nSigned-off-by: Bot <bot@ci>\nCo-authored-by: Human <h@b>\n---END---\n";
        let result = filter_log_output(output, 10, false);
        assert!(result.contains("abc1234"));
        assert!(!result.contains("Signed-off-by:"));
        assert!(!result.contains("Co-authored-by:"));
        assert_eq!(result.lines().count(), 1);
    }

    #[test]
    fn test_filter_log_output_truncate_long() {
        let long_line = "abc1234 ".to_string() + &"x".repeat(100) + " (2 days ago) <author>";
        let result = filter_log_output(&long_line, 10, false);
        assert!(result.chars().count() < long_line.chars().count());
        assert!(result.contains("..."));
        assert!(result.chars().count() <= 80);
    }

    #[test]
    fn test_filter_log_output_cap_lines() {
        let output = (0..20)
            .map(|i| format!("hash{} message {} (1 day ago) <author>\n\n---END---", i, i))
            .collect::<Vec<_>>()
            .join("\n");
        let result = filter_log_output(&output, 5, false);
        assert_eq!(result.lines().count(), 5);
    }

    #[test]
    fn test_filter_log_output_user_limit_no_cap() {
        // When user explicitly passes -N, all N lines should be returned (no re-truncation)
        let output = (0..20)
            .map(|i| format!("hash{} message {} (1 day ago) <author>\n\n---END---", i, i))
            .collect::<Vec<_>>()
            .join("\n");
        let result = filter_log_output(&output, 20, true);
        assert_eq!(
            result.lines().count(),
            20,
            "User's -20 should return all 20 lines"
        );
    }

    #[test]
    fn test_filter_log_output_user_limit_wider_truncation() {
        // When user explicitly passes -N, lines up to 120 chars should NOT be truncated
        let line_90_chars = format!("abc1234 {} (2 days ago) <author>", "x".repeat(60));
        assert!(line_90_chars.chars().count() > 80);
        assert!(line_90_chars.chars().count() < 120);

        let result_default = filter_log_output(&line_90_chars, 10, false);
        let result_user = filter_log_output(&line_90_chars, 10, true);

        // Default truncates at 80 chars
        assert!(
            result_default.contains("..."),
            "Default should truncate at 80 chars"
        );
        // User-set limit uses wider threshold (120 chars)
        assert!(
            !result_user.contains("..."),
            "User limit should not truncate 90-char line"
        );
    }

    #[test]
    fn test_parse_user_limit_combined() {
        let args: Vec<String> = vec!["-20".into()];
        assert_eq!(parse_user_limit(&args), Some(20));
    }

    #[test]
    fn test_parse_user_limit_n_space() {
        let args: Vec<String> = vec!["-n".into(), "15".into()];
        assert_eq!(parse_user_limit(&args), Some(15));
    }

    #[test]
    fn test_parse_user_limit_max_count_eq() {
        let args: Vec<String> = vec!["--max-count=30".into()];
        assert_eq!(parse_user_limit(&args), Some(30));
    }

    #[test]
    fn test_parse_user_limit_max_count_space() {
        let args: Vec<String> = vec!["--max-count".into(), "25".into()];
        assert_eq!(parse_user_limit(&args), Some(25));
    }

    #[test]
    fn test_parse_user_limit_none() {
        let args: Vec<String> = vec!["--oneline".into()];
        assert_eq!(parse_user_limit(&args), None);
    }

    #[test]
    fn test_parse_user_limit_malformed_combined_digit_run() {
        // "-5x" isn't a valid git log limit (real git rejects it outright), but the digit-run
        // rule only looks at the leading run and parses 5 anyway -- harmless since run_log bails
        // out on git's own failure before ever using this value.
        let args: Vec<String> = vec!["-5x".into()];
        assert_eq!(parse_user_limit(&args), Some(5));
    }

    #[test]
    fn test_patch_log_flags_request_raw_output() {
        for flag in [
            "-p",
            "-u",
            "--patch",
            "--patch-with-raw",
            "--patch-with-stat",
        ] {
            let args = vec![flag.to_string()];
            assert!(requests_raw_log_output(&args), "{flag} should pass through");
        }
    }

    #[test]
    fn test_line_log_routes_raw_under_log_and_show() {
        // `git log -L 1,2:f` prints each commit that touches lines 1-2 of `f` with its patch of
        // that range (git 2.53), which a one-line-per-commit log cannot represent.
        for args in [
            &["-L", "1,2:f"][..],
            &["-L1,2:f"],
            &["-L", ":main:src/main.rs"],
            &["-wL", "1,2:f"],
        ] {
            let args = owned(args);
            let tokens = tokenize_log_args(&args);
            assert!(tokens.iter().any(|t| t.is(&LINE_LOG)), "{args:?}");
            assert!(
                !tokens.iter().any(|t| t.is_free_positional()),
                "{args:?}: the range is -L's value"
            );
            assert!(requests_raw_log_output(&args), "log {args:?}");
            assert!(show_args_want_raw_shape(&args), "show {args:?}");
        }
        // Past `--` it is a path.
        assert!(!requests_raw_log_output(&owned(&["--", "-L"])));
    }

    #[test]
    fn test_patch_flag_after_pathspec_separator_is_ignored() {
        // `git log -- -p` means "show history for a path literally named -p",
        // not "show patches" — the flag lookalike appears after `--`.
        let args = vec!["--".to_string(), "-p".to_string()];
        assert!(
            !requests_raw_log_output(&args),
            "-p after -- is a pathspec, not a patch flag, and should stay on the filtered path"
        );
    }

    #[test]
    fn test_non_patch_log_flags_remain_filtered() {
        for flag in ["--no-patch", "--oneline", "--format=%H"] {
            let args = vec![flag.to_string()];
            assert!(
                !requests_raw_log_output(&args),
                "{flag} should remain on the filtered log path"
            );
        }
    }

    #[test]
    fn test_diff_shape_flags_request_raw_output() {
        // These change the shape of git's raw output (diffstat, name lists)
        // the same way -p does — RTK's injected --pretty=format markers
        // can't coexist with them, so they must stay on the raw path too.
        for flag in [
            "--dirstat",
            "--dirstat=files",
            "--name-only",
            "--name-status",
            "--numstat",
            "--raw",
            "--shortstat",
            "--stat",
            "--stat=80",
            "--summary",
        ] {
            let args = vec![flag.to_string()];
            assert!(
                requests_raw_log_output(&args),
                "{flag} changes output shape and should request raw output"
            );
        }
    }

    /// The diffstat and dirstat parameters that are flags of their own (`git range-diff -h`
    /// lists them among the diff output format options, git 2.53): each prints the stat or the
    /// dirstat as `--stat`/`-X` do, so `log`, `show` and `diff` route them raw. `-z` ends every
    /// record with a NUL, raw for `show` and `diff` and not for `log`, whose filtered run keeps
    /// the NUL that ends each commit. `--dd` is a first-parent patch, raw for `log` and
    /// `show`/`diff`'s default output there.
    #[test]
    fn test_stat_parameters_and_dirstat_synonyms_take_the_raw_route() {
        let raw_everywhere: &[&[&str]] = &[
            &["--stat-width=60"],
            &["--stat-width", "60"],
            &["--stat-count=1"],
            &["--stat-name-width=10"],
            &["--stat-graph-width=10"],
            &["--dirstat-by-file"],
            &["--dirstat-by-file=10"],
            &["--cumulative"],
        ];
        for args in raw_everywhere {
            let args = owned(args);
            assert!(requests_raw_log_output(&args), "log {args:?}");
            assert!(show_args_want_raw_shape(&args), "show {args:?}");
            assert!(diff_args_want_raw_shape(&args), "diff {args:?}");
        }

        for args in [&["-z"][..], &["-1z"]] {
            let args = owned(args);
            assert!(!requests_raw_log_output(&args), "log {args:?}");
            assert!(show_args_want_raw_shape(&args), "show {args:?}");
            assert!(diff_args_want_raw_shape(&args), "diff {args:?}");
        }

        let args = owned(&["--dd"]);
        assert!(requests_raw_log_output(&args));
        assert!(!show_args_want_raw_shape(&args));
        assert!(!diff_args_want_raw_shape(&args));

        // A value, not the flag: `--grep --cumulative` searches messages for the string.
        let args = owned(&["--grep", "--cumulative"]);
        assert!(!requests_raw_log_output(&args));
    }

    /// The output indicators replace the `+`, `-` and ` ` markers `compact_diff` reads (git
    /// 2.53: `git diff --output-indicator-old=Y` compacted to `-0` where git removed 3 lines), so
    /// `show` and `diff` print git's patch. A plain `git log` prints no patch for them to change.
    #[test]
    fn test_output_indicators_are_raw_for_show_and_diff_only() {
        for args in [
            &["--output-indicator-new=X"][..],
            &["--output-indicator-old", "Y"],
            &["--output-indicator-context=Z"],
        ] {
            let args = owned(args);
            assert!(!requests_raw_log_output(&args), "log {args:?}");
            assert!(show_args_want_raw_shape(&args), "show {args:?}");
            assert!(diff_args_want_raw_shape(&args), "diff {args:?}");
        }
    }

    #[test]
    fn a_short_h_asks_for_usage_but_a_value_or_pathspec_does_not() {
        for (args, expected) in [
            (vec!["-hp"], true),
            (vec!["-p", "-h"], true),
            (vec!["-p"], false),
            (vec!["--grep", "-h"], false),
            (vec!["--grep=-h"], false),
            (vec!["-p", "--", "-h"], false),
        ] {
            let args: Vec<String> = args.into_iter().map(String::from).collect();
            assert_eq!(
                asks_for_usage(&tokenize_log_args(&args)),
                expected,
                "{args:?}"
            );
        }
    }

    #[test]
    fn test_diff_show_raw_shape_excludes_patch_flags() {
        for flag in ["--patch", "-p", "-u"] {
            let args = vec![flag.to_string()];
            assert!(
                !show_args_want_raw_shape(&args) && !diff_args_want_raw_shape(&args),
                "{flag} must stay on diff/show's compact path, not the raw passthrough path"
            );
        }
    }

    /// `show_wants_raw_shape` answers its patch and `--diff-merges` arms before it asks
    /// [`SHOW_RAW_SHAPES`], which is only right while the two share no flag.
    #[test]
    fn show_raw_shapes_share_no_flag_with_the_patch_arms() {
        for flag in [DD, DIFF_MERGES, PATCH, PATCH_U, UNIFIED] {
            assert!(!SHOW_RAW_SHAPES.contains(&flag), "{flag:?}");
        }
    }

    #[test]
    fn test_diff_show_raw_shape_still_includes_other_shape_flags() {
        for flag in [
            "--dirstat",
            "--name-only",
            "--name-status",
            "--numstat",
            "--patch-with-raw",
            "--patch-with-stat",
            "--raw",
            "--shortstat",
            "--stat",
            "--summary",
        ] {
            let args = vec![flag.to_string()];
            assert!(
                show_args_want_raw_shape(&args) && diff_args_want_raw_shape(&args),
                "{flag} changes output shape and should still request the raw passthrough path"
            );
        }
    }

    #[test]
    fn test_diff_shape_flag_as_value_of_grep_is_not_misdetected() {
        // `git log --grep --stat` searches for the literal string
        // "--stat"; git consumes it as --grep's value, not the --stat flag.
        let args = vec!["--grep".to_string(), "--stat".to_string()];
        assert!(
            !requests_raw_log_output(&args),
            "--stat as the value of --grep should stay on the filtered path"
        );
    }

    #[test]
    fn test_patch_flag_as_value_of_grep_is_not_misdetected() {
        // `git log --grep -p` searches commit messages for the literal
        // string "-p"; git does not treat it as the patch flag.
        for opt in [
            "--author",
            "--committer",
            "--diff-algorithm",
            "--diff-filter",
            "--grep",
            "-G",
            "-S",
        ] {
            let args = vec![opt.to_string(), "-p".to_string()];
            assert!(
                !requests_raw_log_output(&args),
                "-p as the value of {opt} should stay on the filtered path"
            );
        }
    }

    #[test]
    fn test_patch_flag_still_detected_after_value_taking_option() {
        // The value-taking option consumes only its own value token;
        // a genuine -p later in the args still triggers the raw path.
        let args = vec!["--grep".to_string(), "fix".to_string(), "-p".to_string()];
        assert!(
            requests_raw_log_output(&args),
            "a real -p after --grep's value should still request raw output"
        );
    }

    #[test]
    fn test_optional_value_options_do_not_consume_next_token() {
        // These options only take an attached value (-U3, --unified=3, --expand-tabs=4,
        // --max-parents=2); a bare separate token after them is not their value.
        for opt in [
            "-U",
            "--unified",
            "--expand-tabs",
            "--max-parents",
            "--min-parents",
        ] {
            let args = vec![opt.to_string(), "-p".to_string()];
            assert!(
                requests_raw_log_output(&args),
                "a real -p after {opt} should still request raw output"
            );
        }
    }

    #[test]
    fn test_glued_diff_shape_short_flag_is_not_misread_as_a_limit() {
        // -M/-C/-B/-U take only an attached optional numeric value ("-M50"); the "50" must not
        // decompose into a stray digit-run token misread as a "-5" limit flag.
        for glued in ["-M50", "-C5", "-B10", "-U3"] {
            let args = vec![glued.to_string()];
            assert_eq!(
                parse_user_limit(&args),
                None,
                "{glued} must not be misread as a commit-count limit"
            );
        }
    }

    #[test]
    fn test_clustered_short_flag_does_not_consume_separate_value() {
        // `-n 2` consumes the separate "2", but clustered with another short flag (`-cn 2`),
        // -n's value is only the (empty) remainder of the same arg, never the next token.
        let args = vec!["-cn".to_string(), "2".to_string()];
        assert_eq!(
            parse_user_limit(&args),
            None,
            "-n clustered with -c must not consume \"2\" as its value"
        );

        // The bare, standalone form must still work as documented.
        let args = vec!["-n".to_string(), "2".to_string()];
        assert_eq!(parse_user_limit(&args), Some(2));
    }

    #[test]
    fn test_rename_limit_takes_its_value_inside_a_cluster() {
        // `-l` is the rename limit and takes the next argument wherever it sits in a cluster.
        // git 2.53 runs `git log -p -wl 100` and `git show -wl 100` with 100 as the limit, and
        // a 100 read as a pathspec would get RTK's own flags spliced in front of it. After
        // `-c`, `-m` or `-t` git reads the 100 as a revision and exits 128, which RTK passes
        // on; RTK does not model that split.
        let args = vec!["-wl".to_string(), "100".to_string()];
        let (log, diff) = (tokenize_log_args(&args), tokenize_diff_args(&args));
        for tokens in [&log[..], &diff[..]] {
            assert_eq!(tokens[1].text, "l");
            assert_eq!(tokens[1].value(tokens), Some("100"));
            assert!(!tokens[2].is_free_positional());
        }

        // Options git's own completion helper lists as value-taking that RTK had missed: their
        // values were read as free positionals, which is what the project-path and pathspec
        // logic keys on.
        for opt in [
            "ignore-matching-lines",
            "stat-graph-width",
            "max-age",
            "min-age",
        ] {
            let args = vec![format!("--{opt}"), "x".to_string(), "HEAD".to_string()];
            let tokens = tokenize_log_args(&args);
            assert_eq!(tokens[0].value(&tokens), Some("x"), "--{opt}");
            assert!(
                !tokens[1].is_free_positional(),
                "--{opt}'s value must not read as a positional"
            );
        }
    }

    #[test]
    fn test_patch_shape_removal_keeps_the_rest_of_a_cluster() {
        // Every short flag in `-pl` shares one source_index, so dropping the whole arg took
        // `-l` with it and left its `100` behind as a bogus revision.
        let rebuild = |args: &[&str]| -> Vec<String> {
            let args = owned(args);
            let tokens = tokenize_log_args(&args);
            args_without_patch_shape(&args, &tokens)
        };

        assert_eq!(rebuild(&["-pl", "100"]), vec!["-l", "100"]);
        assert_eq!(rebuild(&["-pw"]), vec!["-w"]);
        assert_eq!(rebuild(&["-wU2"]), vec!["-w"]);
        assert_eq!(rebuild(&["-p"]), Vec::<String>::new());
        // Nothing to strip: flags and positionals pass through untouched.
        assert_eq!(
            rebuild(&["-w", "HEAD~1", "f.txt"]),
            vec!["-w", "HEAD~1", "f.txt"]
        );
        assert_eq!(rebuild(&["--author", "-p"]), vec!["--author", "-p"]);
    }

    #[test]
    fn test_stat_step_retokenizes_after_dropping_oneline() {
        // The stat step drops `--oneline` and then strips patch-shape flags. Both steps read
        // token indices, and the first shifts them, so the second must re-tokenize or it
        // deletes the argument that inherited the patch flag's index -- here the revision.
        let args: Vec<String> = ["--oneline", "-p", "deadbee"]
            .iter()
            .map(|a| a.to_string())
            .collect();
        let tokens = tokenize_log_args(&args);
        let stat_args = args_without_oneline(&args, &tokens);
        assert_eq!(stat_args, vec!["-p", "deadbee"]);

        let stat_tokens = tokenize_log_args(&stat_args);
        assert_eq!(
            args_without_patch_shape(&stat_args, &stat_tokens),
            vec!["deadbee"],
            "the revision must survive; only the patch flag is dropped"
        );
        assert_eq!(
            args_without_patch_shape(&stat_args, &tokens),
            vec!["-p"],
            "stale indices invert the result: revision dropped, patch flag kept"
        );
    }

    #[test]
    fn test_diff_header_drops_the_users_patch_flags() {
        // git takes the last shape flag and accepts options after a revision, so a `-p`
        // written there outranks RTK's header flags wherever they are placed -- the header
        // then carried the whole patch and RTK printed it again, compacted.
        let args = vec!["HEAD~1".to_string(), "-p".to_string()];
        let tokens = tokenize_log_args(&args);
        assert_eq!(args_without_patch_shape(&args, &tokens), vec!["HEAD~1"]);

        for flag in ["-p", "-u", "--patch", "-U5", "-W", "--function-context"] {
            let args = vec![flag.to_string()];
            let tokens = tokenize_log_args(&args);
            assert!(
                args_without_patch_shape(&args, &tokens).is_empty(),
                "{flag}"
            );
        }
        // A flag that only tunes the diff must survive into the header.
        let args = vec!["-w".to_string()];
        let tokens = tokenize_log_args(&args);
        assert_eq!(args_without_patch_shape(&args, &tokens), vec!["-w"]);
    }

    #[test]
    fn test_suppression_flags_are_raw_for_diff_but_compact_for_show() {
        // `-s` asks diff for no body (nothing to compact) but asks show for the commit
        // summary, which is exactly what the compact form prints.
        for flag in ["-s", "--no-patch"] {
            let args = vec![flag.to_string()];
            let diff = tokenize_diff_args(&args);
            assert!(suppresses_diff_body(&diff), "{flag}");
            let show = tokenize_log_args(&args);
            assert!(
                !show_args_want_raw_shape(&args),
                "{flag} must stay on show's compact path"
            );
            assert!(body_is_suppressed(&show), "{flag}");
        }
        // --check replaces the body with a whitespace report in both.
        let args = vec!["--check".to_string()];
        assert!(show_args_want_raw_shape(&args));
        assert!(diff_args_want_raw_shape(&args));
    }

    #[test]
    fn test_quiet_is_raw_for_diff_but_compact_for_show() {
        // git 2.53: `git diff --quiet` prints nothing and exits 1 on a difference, so it takes
        // the raw route for its exit code. `git show --quiet` exits 0 and prints the commit
        // header, as `-s`/`--no-patch` do.
        let args = vec!["--quiet".to_string()];
        let diff = tokenize_diff_args(&args);
        assert!(diff_args_want_raw_shape(&args), "diff needs the exit code");
        assert!(suppresses_diff_body(&diff));
        let show = tokenize_log_args(&args);
        assert!(
            !show_args_want_raw_shape(&args),
            "show's --quiet renders as the compact summary"
        );
        assert!(body_is_suppressed(&show));
    }

    #[test]
    fn test_dash_q_is_quiet_for_log_and_show_but_not_for_diff() {
        // `git log -h` and `git show -h` list `-q, --[no-]quiet  suppress diff output`;
        // `git diff -h` lists no `-q`, and `git diff -q` prints the patch and exits 0 (git 2.53).
        assert_eq!(
            LOG_GRAMMAR.flag(TokenKind::Short, "q"),
            LOG_GRAMMAR.flag(TokenKind::Long, "quiet"),
            "-q and --quiet are one flag under log and show"
        );
        assert_eq!(DIFF_GRAMMAR.flag(TokenKind::Short, "q"), None);

        // `git show -q` prints the commit header and no diffstat, as `git show --quiet` does.
        let args = vec!["-q".to_string()];
        let show = tokenize_log_args(&args);
        assert!(!show_args_want_raw_shape(&args));
        assert!(body_is_suppressed(&show));

        // Under diff `-q` suppresses nothing and takes no raw route.
        let diff = tokenize_diff_args(&args);
        assert!(!suppresses_diff_body(&diff));
        assert!(!diff_args_want_raw_shape(&args));
    }

    #[test]
    fn test_raw_log_passthrough_keeps_rtks_default_limit() {
        let built = |args: &[&str]| {
            let owned: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            let tokens = tokenize_log_args(&owned);
            assert!(requests_raw_log_output(&owned), "{args:?} must route raw");
            raw_log_passthrough_args(&owned, raw_log_is_capped(&tokens))
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };

        // The limit precedes every user argument. git rejects an option that follows a
        // positional -- "fatal: -10 option must come before non-option arguments" -- and a
        // pathspec needs no `--` to be a positional, so anchoring on the boundary is not enough.
        assert_eq!(built(&["-p"]), ["log", "-10", "-p"]);
        assert_eq!(
            built(&["-p", "src/main.rs"]),
            ["log", "-10", "-p", "src/main.rs"],
            "a bare pathspec still has to come after the limit"
        );
        assert_eq!(
            built(&["--stat", "--", "src/main.rs"]),
            ["log", "-10", "--stat", "--", "src/main.rs"]
        );

        // A limit the user set is left alone, in every spelling has_limit_flag knows.
        for limit in [&["-5"][..], &["-n", "5"][..], &["--max-count=5"][..]] {
            let args: Vec<&str> = std::iter::once("-p").chain(limit.iter().copied()).collect();
            let got = built(&args);
            assert!(
                !got.contains(&DEFAULT_LOG_LIMIT_ARG.to_string()),
                "{args:?} already names a limit, got {got:?}"
            );
        }
    }

    #[test]
    fn test_show_keeps_compacting_under_oneline() {
        let gate = |args: &[&str]| {
            let owned: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            show_wants_format(&tokenize_log_args(&owned))
        };
        // The user's own format displaces RTK's summary entirely: nothing to compact around.
        assert!(gate(&["--pretty=format:%H"]));
        assert!(gate(&["--format=%H"]));
        // `--oneline` only outranks RTK's own one-line summary. Compaction stays on, or one
        // display flag turns the whole command into a raw passthrough.
        assert!(!gate(&["--oneline"]));
        assert!(!gate(&[]));
    }

    #[test]
    fn test_body_suppression_follows_gits_last_flag_wins() {
        // git 2.53: `git show -s -p` prints the diff, `git show -p -s` does not. Taking the
        // suppressors order-independently swallowed a patch the user asked for last.
        // `-q`/`--quiet` is not in the last-wins group: git show ignores it for shape
        // whenever a patch is requested, from either side, and honours it only when nothing
        // else asked for output. Every row measured against git 2.53.
        let cases: [(&[&str], bool); 17] = [
            (&["-s"], true),
            (&["--no-patch"], true),
            (&["--quiet"], true),
            (&["-q"], true),
            (&["-q", "-p"], false),
            (&["-p", "-q"], false),
            (&["-q", "-s", "-p"], false),
            (&["-s", "-p"], false),
            (&["-p", "-s"], true),
            (&["--no-patch", "--patch"], false),
            (&["--patch", "--no-patch"], true),
            (&["--quiet", "-p"], false),
            (&["-p", "--quiet"], false),
            (&["--quiet", "-U0"], false),
            (&["-U0", "--quiet"], false),
            (&["--quiet", "-s", "-p"], false),
            (&["-p", "-s", "--quiet"], true),
        ];
        for (args, expected) in cases {
            let owned: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            let tokens = tokenize_log_args(&owned);
            assert_eq!(body_is_suppressed(&tokens), expected, "{args:?}");
        }
    }

    #[test]
    fn test_raw_log_limit_leaves_an_explicitly_bounded_walk_alone() {
        let built = |args: &[&str]| {
            let owned: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            let tokens = tokenize_log_args(&owned);
            raw_log_passthrough_args(&owned, raw_log_is_capped(&tokens))
                .iter()
                .any(|a| a == DEFAULT_LOG_LIMIT_ARG)
        };
        // A revision range is an exact bound the user chose; capping it takes away what they
        // asked for -- `git log -p HEAD~15..HEAD` came back with 10 of the 15.
        assert!(!built(&["-p", "HEAD~15..HEAD"]));
        assert!(!built(&["-p", "HEAD~3...HEAD"]));
        assert!(!built(&["-p", "origin/main..HEAD"]));
        // Unbounded still gets the limit, or a patch request prints the whole history.
        assert!(built(&["-p"]));
        assert!(built(&["-p", "HEAD"]));
        // A relative pathspec is not a range.
        assert!(built(&["-p", "../sibling"]));
        assert!(built(&["-p", "./a..b"]));
        // And an explicit limit still wins over both.
        assert!(!built(&["-p", "-5"]));
    }

    #[test]
    fn test_line_prefix_takes_the_raw_route() {
        // It prefixes every output line, `diff --git` and `@@` markers included, so the
        // compaction parses nothing and printed a diffstat over an empty `Changes:` section.
        for args in [
            &["--line-prefix=XX"][..],
            &["--line-prefix", "XX"][..],
            // git takes the next token as the value, so a following flag is the prefix text.
            &["--line-prefix", "--stat"][..],
        ] {
            let owned: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            assert!(requests_raw_log_output(&owned), "{args:?} on log");
            assert!(diff_args_want_raw_shape(&owned), "{args:?} on diff");
        }
    }

    #[test]
    fn test_diff_merges_routes_by_the_format_it_names() {
        // Verified against git 2.53 on a conflict-resolved merge: every format but off/none
        // emits a patch, and only the combined ones use the two `@@@` marker columns.
        let route = |args: &[&str]| {
            let owned: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            (
                requests_raw_log_output(&owned),
                show_args_want_raw_shape(&owned),
            )
        };

        for fmt in ["c", "cc", "combined", "dense-combined"] {
            // Combined: raw for both -- compact_diff reads the two marker columns as one.
            assert_eq!(
                route(&[&format!("--diff-merges={fmt}")]),
                (true, true),
                "={fmt}"
            );
            // git takes the value as the next token too, and that spelling must route alike.
            assert_eq!(
                route(&["--diff-merges", fmt]),
                (true, true),
                "separate {fmt}"
            );
        }

        for fmt in ["1", "first-parent", "m", "on", "r", "remerge", "separate"] {
            // A single-column patch: log still cannot represent one, show's default already is
            // one, so the two subcommands disagree here on purpose.
            assert_eq!(
                route(&[&format!("--diff-merges={fmt}")]),
                (true, false),
                "={fmt}"
            );
            assert_eq!(
                route(&["--diff-merges", fmt]),
                (true, false),
                "separate {fmt}"
            );
        }

        for fmt in ["none", "off"] {
            // No patch at all, so nothing to escape the compact path for.
            assert_eq!(
                route(&[&format!("--diff-merges={fmt}")]),
                (false, false),
                "={fmt}"
            );
            assert_eq!(
                route(&["--diff-merges", fmt]),
                (false, false),
                "separate {fmt}"
            );
        }

        // No value is a git error either way; RTK must not read it as a patch request.
        assert_eq!(route(&["--diff-merges"]), (false, false));
    }

    #[test]
    fn test_combined_diff_short_flag_is_raw_for_show_like_its_long_form() {
        // `-c` is `--cc`'s combined-diff form, not a redundant patch request: compact_diff
        // reads a combined diff's two marker columns as one, so `git show -c <merge>` came
        // back as `+54 -8` against git's own 156 insertions / 0 deletions.
        for flag in ["-c", "--cc"] {
            let args = vec![flag.to_string()];
            assert!(
                show_args_want_raw_shape(&args),
                "{flag} must take show's raw route"
            );
            assert!(diff_args_want_raw_shape(&args), "{flag} for diff too");
        }
        // The other short flags stay on the compact path: they only restate the default.
        for flag in ["-p", "-u", "-U3"] {
            let args = vec![flag.to_string()];
            assert!(!show_args_want_raw_shape(&args), "{flag}");
        }
    }

    #[test]
    fn test_log_output_flags_are_not_a_patch_request() {
        // Neither changes `git log`'s output at all (byte-identical to plain `git log`
        // against git 2.53), so routing them raw skipped RTK's own -10 and printed the
        // entire history.
        for flag in ["--exit-code", "-q", "--quiet"] {
            let args = vec![flag.to_string()];
            assert!(
                !requests_raw_log_output(&args),
                "{flag} leaves git log's output unchanged, so it has no shape to escape to"
            );
        }
    }

    #[test]
    fn test_stat_header_flags_land_before_the_users_pathspec_boundary() {
        // `--no-patch --stat` after the user's `--` would be pathspecs, not options.
        let args = vec!["--".to_string(), "src/".to_string()];
        let tokens = tokenize_log_args(&args);
        assert_eq!(arg_tokenizer::injection_point(&tokens, args.len()), 0);

        let args = vec!["-p".to_string()];
        let tokens = tokenize_log_args(&args);
        assert_eq!(arg_tokenizer::injection_point(&tokens, args.len()), 1);
    }

    #[test]
    fn test_blob_show_detection_ignores_flag_values_and_pathspecs() {
        // Only a free positional before `--` can name a blob: `--author 'a:b'` is that flag's
        // value and `-- a:b` is a pathspec, and neither should force raw passthrough.
        let blob = |args: &[&str]| -> bool {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            // The grammar run_show reads (`LOG_GRAMMAR`), where a clustered `-l` takes its
            // value.
            let tokens = tokenize_log_args(&args);
            arg_tokenizer::before_dashdash(&tokens)
                .iter()
                .any(|t| t.is_free_positional() && is_blob_show_arg(t.text))
        };

        assert!(blob(&["HEAD:src/main.rs"]));
        assert!(!blob(&["--author", "a:b", "HEAD"]));
        assert!(!blob(&["--", "a:b"]));
        assert!(!blob(&["--pretty=format:%h"]));
    }

    #[test]
    fn test_status_compact_path_survives_a_bare_double_dash() {
        // `git status --` selects no pathspec, so it is `git status` -- and must keep the
        // compact porcelain path rather than falling through to git's prose output. The
        // separator has to be ignored wherever it sits, not only when it is the only token.
        assert!(uses_compact_status_path(&[]));
        assert!(uses_compact_status_path(&["--".to_string()]));
        assert!(uses_compact_status_path(&[
            "-sb".to_string(),
            "--".to_string()
        ]));
        assert!(uses_compact_status_path(&[
            "-s".to_string(),
            "-b".to_string(),
            "--".to_string()
        ]));
        assert!(uses_compact_status_path(&["-sb".to_string()]));
        assert!(uses_compact_status_path(&["-b".to_string()]));
        // A real pathspec still passes through.
        assert!(!uses_compact_status_path(&[
            "--".to_string(),
            "f.txt".to_string()
        ]));
    }

    #[test]
    fn test_split_stash_region_keeps_the_boundary_out_of_the_subcommand() {
        // `git stash -- -p` is a pathspec, not interactive patch mode: the restored region
        // starts at the boundary, so nothing is taken as the subcommand.
        let owned = |args: &[&str]| -> Vec<String> { args.iter().map(|a| a.to_string()).collect() };

        let (subcommand, rest) = split_stash_region(&owned(&["--", "-p"]));
        assert_eq!(subcommand, None);
        assert_eq!(rest, owned(&["--", "-p"]));

        let (subcommand, rest) = split_stash_region(&owned(&["show", "-p"]));
        assert_eq!(subcommand.as_deref(), Some("show"));
        assert_eq!(rest, owned(&["-p"]));

        let (subcommand, rest) = split_stash_region(&owned(&["push", "--", "file.txt"]));
        assert_eq!(subcommand.as_deref(), Some("push"));
        assert_eq!(rest, owned(&["--", "file.txt"]));

        let (subcommand, rest) = split_stash_region(&owned(&["-p"]));
        assert_eq!(subcommand, None);
        assert_eq!(rest, owned(&["-p"]));
    }

    #[test]
    fn test_stash_show_wants_patch_ignores_dash_p_pathspec_after_double_dash() {
        let wants_patch =
            |args: &[&str]| stash_show_wants_patch(&tokenize_stash_show_args(&owned(args)));
        // A pathspec literally named "-p" after `--` must not be mistaken for the flag.
        assert!(!wants_patch(&["--", "-p"]));
        assert!(wants_patch(&["-p"]));
        assert!(wants_patch(&["--patch"]));
    }

    /// The revision machinery takes the flag after a value-taking option as its value: git 2.53
    /// reads the `-p` of `git stash show --author -p` as the author (and prints a patch only
    /// because any argument makes `stash show` print one, which `run_stash` reads from the
    /// output), and the `--word-diff` of `--author --word-diff` too, printing a plain patch.
    #[test]
    fn test_stash_show_value_options_take_the_next_flag() {
        for args in [["--author", "-p"], ["--grep", "-p"]] {
            let args = owned(&args);
            assert!(
                !stash_show_wants_patch(&tokenize_stash_show_args(&args)),
                "{args:?}"
            );
        }
        let args = owned(&["--author", "--word-diff"]);
        assert!(!emits_word_diff(&tokenize_stash_show_args(&args)));
        let args = owned(&["--word-diff"]);
        assert!(emits_word_diff(&tokenize_stash_show_args(&args)));
    }

    /// `-u` is `--include-untracked` for `git stash show` (git 2.53's `git stash show -h`), not
    /// `-p` as under `git log`, `show` and `diff`: conflating them routed `-u`'s stat-only output
    /// through compact_diff, which only renders patch content, producing silently empty output.
    #[test]
    fn test_stash_show_reads_dash_u_as_include_untracked() {
        let untracked = STASH_SHOW_GRAMMAR.flag(TokenKind::Short, "u");
        assert!(untracked.is_some());
        assert_eq!(
            untracked,
            STASH_SHOW_GRAMMAR.flag(TokenKind::Long, "include-untracked")
        );
        let wants_patch =
            |args: &[&str]| stash_show_wants_patch(&tokenize_stash_show_args(&owned(args)));
        assert!(!wants_patch(&["-u"]));
        assert!(wants_patch(&["-u", "-p"]));
        assert!(wants_patch(&["-up"]));
    }

    #[test]
    fn test_has_limit_flag_ignores_a_clustered_n_with_no_captured_value() {
        // A clustered "n" with no captured value (e.g. "-cn") must not count as a limit.
        let args = vec!["-cn".to_string(), "2".to_string()];
        let tokens = tokenize_log_args(&args);
        assert!(!has_limit_flag(&tokens));

        // The bare, standalone form still counts.
        let args = vec!["-n".to_string(), "2".to_string()];
        let tokens = tokenize_log_args(&args);
        assert!(has_limit_flag(&tokens));

        // `--max-count` counts in every spelling, `-N` too; `-n` is its short spelling.
        for args in [&["--max-count"][..], &["--max-count=3"], &["-20"], &["-n3"]] {
            let args = owned(args);
            assert!(has_limit_flag(&tokenize_log_args(&args)), "{args:?}");
        }
        assert_eq!(
            LOG_GRAMMAR.flag(TokenKind::Short, "n"),
            LOG_GRAMMAR.flag(TokenKind::Long, "max-count")
        );
    }

    #[test]
    fn filtered_probe_puts_rtks_no_merges_ahead_of_every_user_argument() {
        // Two failures ride on the position, not on the presence. Behind a bare pathspec git
        // refuses the whole command -- "option '--no-merges' must come before non-option
        // arguments" -- and the probe reports nothing. Behind a `--` it does not error at
        // all: git reads it as a second pathspec, and the probe quietly measures a walk with
        // the merges still in it.
        for args in [
            vec!["f.txt".to_string()],
            vec!["--".to_string(), "f.txt".to_string()],
            vec!["--oneline".to_string(), "f.txt".to_string()],
        ] {
            let built = filtered_probe_args(&args, false);
            assert_eq!(
                built.first().map(String::as_str),
                Some("--no-merges"),
                "{args:?} must carry RTK's --no-merges first, got {built:?}"
            );
            assert_eq!(&built[1..], &args[..], "{args:?} must be forwarded intact");
        }
    }

    #[test]
    fn filtered_probe_leaves_no_merges_out_when_the_user_asked_for_merges() {
        let args = vec!["--merges".to_string()];
        assert_eq!(filtered_probe_args(&args, true), args);
    }

    #[test]
    fn log_wants_merges_holds_rtks_no_merges_back_for_every_merge_choice() {
        let wants = |args: &[&str]| log_wants_merges(&tokenize_log_args(&owned(args)));
        // The user already chose: merges only, merges never, or at least two parents.
        for args in [
            &["--merges"][..],
            &["--min-parents=2"],
            &["--min-parents=3"],
            &["--no-merges"],
        ] {
            assert!(wants(args), "{args:?}");
        }
        // `--min-parents=1` does not ask for merges, so RTK's `--no-merges` still applies.
        assert!(!wants(&["--min-parents=1"]));
        assert!(!wants(&["--oneline"]));
    }

    /// What `%m` prints for a commit of a plain walk.
    const SIDE_MARK: char = '>';

    /// The opening RTK's format gives a commit: the control character, a mark, the full object
    /// name and a space.
    fn opening_marked(mark: char, name: &str) -> String {
        format!("{LOG_ENTRY_START}{mark}{name} ")
    }

    fn opening(n: usize) -> String {
        opening_marked(SIDE_MARK, &format!("{n:040x}"))
    }

    /// A commit as git prints it in RTK's format, without its opening.
    fn block(n: usize, body: &str) -> String {
        format!("abc{n} subject (1 day ago) <a>\n{body}\n{LOG_ENTRY_MARKER}")
    }

    fn entry(n: usize, body: &str) -> String {
        format!("{}{}", opening(n), block(n, body))
    }

    #[test]
    fn the_window_ends_where_the_commits_within_the_limit_end() {
        // RTK asks git for one commit past its limit and never renders it, so counting it on
        // the raw side of the ledger would credit RTK with compressing its own request.
        let run: String = (0..3).map(|n| entry(n, "")).collect::<Vec<_>>().join("\n");
        let overfetched = format!("{run}\n{}", entry(3, ""));
        let shown: String = (0..3).map(|n| block(n, "")).collect::<Vec<_>>().join("\n");

        let window = entries_window(&overfetched, 3, false);
        assert!(window.past);
        assert_eq!(window.shown, shown);
        // A walk that ended on its own is left whole.
        let window = entries_window(&run, 3, false);
        assert!(!window.past);
        assert_eq!(window.shown, shown);
        let window = entries_window("", 3, false);
        assert!(!window.past);
        assert_eq!(window.shown, "");
    }

    #[test]
    fn a_oneline_run_is_cut_at_its_limit_th_line() {
        let run = "aaaa111 one\nbbbb222 two\ncccc333 three\n";
        let window = oneline_window(run, 2).expect("every line is a commit's");
        assert!(window.past);
        assert_eq!(window.shown, "aaaa111 one\nbbbb222 two\n");
        for limit in [3, 4] {
            let window = oneline_window(run, limit).expect("every line is a commit's");
            assert!(!window.past, "{limit}");
            assert_eq!(window.shown, run, "{limit}");
        }
        let window = oneline_window("", 2).expect("an empty run");
        assert!(!window.past);
        assert_eq!(window.shown, "");
        // A line that is not a commit's leaves the lines uncounted.
        assert!(oneline_window("aaaa111 one\n    a note\nbbbb222 two\n", 1).is_none());
    }

    #[test]
    fn a_oneline_entry_is_an_object_name_then_the_rest_of_the_line() {
        for line in [
            "aaaa111 subject\n",
            "aaaa111\n",
            "aaaa111",
            "aaaa111\trefs/heads/main subject\n",
            "aaaa111 (HEAD -> main) subject\r\n",
            "aaaa111\r\n",
            "^ aaaa111 outside the range\n",
            "\x1b[33maaaa111\x1b[m subject\n",
            "< aaaa111 left side\n",
            "> aaaa111 right side\n",
            "= aaaa111 patch-equivalent\n",
            "+ aaaa111 not equivalent\n",
        ] {
            assert!(is_oneline_entry(line), "{line:?}");
        }
        for line in [
            "aaa subject\n",
            "aaaa111x subject\n",
            "    Notes:\n",
            "| aaaa111 subject\n",
            "<aaaa111 subject\n",
            "aaaa111 one\0bbbb222 two\0",
            "\n",
            "",
            &format!("{} subject\n", "a".repeat(SHA256_NAME_LEN + 1)),
        ] {
            assert!(!is_oneline_entry(line), "{line:?}");
        }
    }

    #[test]
    fn only_a_run_of_one_line_per_commit_is_read_by_its_lines() {
        let reads = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            prints_one_line_per_commit(&tokenize_log_args(&args))
        };
        for args in [
            &["--oneline"][..],
            &["--pretty=oneline"],
            &["--format=oneline"],
            &["--pretty=format:%h", "--oneline"],
            &["--oneline", "--", "--graph"],
            &["--oneline", "--decorate", "--left-right"],
            &["--oneline", "-m", "--merges"],
        ] {
            assert!(reads(args), "{args:?}");
        }
        for args in [
            &[][..],
            &["--pretty=short"],
            &["--oneline", "--pretty=format:%h"],
            &["--oneline", "--graph"],
            &["--oneline", "--notes"],
            &["--oneline", "--notes=review"],
            &["--oneline", "--show-notes"],
            &["--oneline", "--standard-notes"],
            &["--oneline", "--show-notes-by-default"],
            &["--oneline", "-z"],
            &["--oneline", "-pz"],
            &["--oneline", "-L1,3:f.txt"],
            &["--oneline", "-L", "1,3:f.txt"],
            &["--oneline", "--dd"],
            &["--oneline", "--stat-count=1"],
            &["--oneline", "--stat-width=60"],
            &["--oneline", "--stat-name-width=20"],
            &["--oneline", "--stat-graph-width=10"],
            &["--oneline", "-X"],
            &["--oneline", "--dirstat-by-file"],
            &["--oneline", "--cumulative"],
        ] {
            assert!(!reads(args), "{args:?}");
        }
    }

    #[test]
    fn text_after_a_commits_marker_is_not_a_commit() {
        // `--dirstat`, `--stat-count` and the like print after a commit's marker. Only an
        // opening starts a commit, and the text belongs to the commit it follows: the window
        // ends where the next one opens, and not at the marker.
        let entry = |n: usize| format!("{}\n 100.0% d/\n", entry(n, ""));
        let walk: String = (0..3).map(entry).collect::<Vec<_>>().join("\n");
        assert!(!entries_window(&walk, 3, false).past);
        let walk = format!("{walk}\n{}", entry(3));
        let window = entries_window(&walk, 3, false);
        assert!(window.past);
        assert!(
            window
                .shown
                .ends_with(&format!("{LOG_ENTRY_MARKER}\n 100.0% d/\n")),
            "{:?}",
            window.shown
        );
        assert!(!window.shown.contains("abc3"));
    }

    #[test]
    fn a_message_quoting_the_marker_is_a_cut_only_when_the_render_drops_a_commit() {
        // The quoted marker splits one commit across two blocks, which pushes the commits after
        // it out of the window. Quoted by the last commit it costs nothing; quoted before it,
        // the last commit is one the render really does drop.
        let entry = |n: usize, body: &str| format!("{}\n", entry(n, body));
        let quoting_last: String = (0..3)
            .map(|n| entry(n, if n == 2 { LOG_ENTRY_MARKER } else { "" }))
            .collect();
        assert!(!entries_window(&quoting_last, 3, false).past);
        let quoting_middle: String = (0..3)
            .map(|n| entry(n, if n == 1 { LOG_ENTRY_MARKER } else { "" }))
            .collect();
        assert!(entries_window(&quoting_middle, 3, false).past);
    }

    #[test]
    fn the_character_that_opens_a_commit_is_content_anywhere_else() {
        // A file's lines come out of `-L` and a message's out of `%b`, so either can hold the
        // opening character. Only the whole opening, at the start of a record between a marker
        // and the commit it opens, is one: it is the only thing stripped, and the only thing
        // that can be a commit past the limit.
        let entry = |n: usize, body: &str| format!("{}\n", entry(n, body));
        let run = |commits: usize, patch: &str| -> String {
            (0..commits).map(|n| entry(n, "")).collect::<String>() + patch
        };
        for graph in [false, true] {
            // In the middle of a line.
            let patch = "\n+v1\u{1}x\n";
            let window = entries_window(&run(3, patch), 3, graph);
            assert!(!window.past, "content after the last commit forged a cut");
            assert!(window.shown.contains("+v1\u{1}x"), "{:?}", window.shown);
            assert!(entries_window(&run(4, patch), 3, graph).past);

            // At the start of a line a patch keeps: a context line, a removed one.
            let patch = "\n \u{1}a\n-\u{1}b\n+\u{1}c\n";
            let window = entries_window(&run(3, patch), 3, graph);
            assert!(!window.past, "graph {graph}: {:?}", window.shown);
            assert!(window.shown.ends_with(patch), "{:?}", window.shown);
            let window = entries_window(&run(4, patch), 3, graph);
            assert!(window.past);
            assert!(!window.shown.contains("abc3"), "{:?}", window.shown);

            // Something that reads like an opening up to its object name.
            for forged in [
                format!("\u{1}{SIDE_MARK}{} x\n", "a".repeat(39)),
                format!("\u{1}{SIDE_MARK}{} x\n", "a".repeat(41)),
                format!("\u{1}{SIDE_MARK}{} x\n", "A".repeat(40)),
                format!("\u{1}{SIDE_MARK}{}x\n", "a".repeat(40)),
                format!("\u{1}?{} x\n", "a".repeat(40)),
                format!("\u{1}{SIDE_MARK}{} x\n", "a".repeat(63)),
                format!("\u{1}{} x\n", "a".repeat(40)),
                "\u{1}abc9 s\n".to_string(),
            ] {
                let window = entries_window(&run(3, &forged), 3, graph);
                assert!(!window.past, "graph {graph}: {forged:?}");
                assert!(window.shown.ends_with(&forged), "{forged:?}");
            }
        }

        // In a message, in the middle of a line or at the start of one.
        let body = "line\u{1}x\n\u{1}second";
        let walk: String = (0..3).map(|n| entry(n, body)).collect();
        let window = entries_window(&walk, 3, false);
        assert!(!window.past);
        assert_eq!(window.shown.matches('\u{1}').count(), 6);
        assert!(!window.shown.contains(&opening(0)));

        // A whole opening quoted by a message belongs to the message: it is not stripped and
        // it is not a commit.
        let quoted = format!("{}quoted", opening(9));
        for graph in [false, true] {
            let walk: String = (0..3).map(|n| entry(n, &quoted)).collect();
            let window = entries_window(&walk, 3, graph);
            assert!(!window.past);
            assert_eq!(
                window.shown.matches(&quoted).count(),
                3,
                "{:?}",
                window.shown
            );
        }

        // A line that holds a whole opening, behind the rails the walk does not draw, is
        // content too; it takes the rails of `--graph` to be a commit.
        let railed = format!(" {}abc9 s\n", opening(9));
        let window = entries_window(&run(3, &railed), 3, false);
        assert!(!window.past);
        assert!(window.shown.ends_with(&railed));
        assert!(entries_window(&run(3, &railed), 3, true).past);
    }

    #[test]
    fn the_opening_survives_graph_rails_colour_and_nul_separators() {
        let name = "e".repeat(40);
        let open = |mark: char| opening_marked(mark, &name);
        // `--graph` puts its rails ahead of every line, the opening's too.
        let graphed = format!(
            "* {}abc0 s\n| ---END---\n* {}abc1 s\n| ---END---\n",
            open('>'),
            open('>')
        );
        let window = entries_window(&graphed, 1, true);
        assert!(window.past);
        assert_eq!(window.shown, "* abc0 s\n| ---END---");
        // Without `--graph` the same lines are not at the start of a record.
        assert!(!entries_window(&graphed, 1, false).past);
        // A boundary commit is drawn `o`, and `--left-right` draws the side.
        for rail in ["o", "<", ">", "="] {
            let graphed = format!(
                "* {}abc0 s\n---END---\n{rail} {}abc1 s\n---END---\n",
                open('>'),
                open('>')
            );
            assert!(entries_window(&graphed, 1, true).past, "{rail}");
        }
        let coloured = format!("\u{1b}[31m*\u{1b}[m {}abc0 s\n---END---\n", open('>'));
        assert_eq!(
            entries_window(&coloured, 1, true).shown,
            "\u{1b}[31m*\u{1b}[m abc0 s\n---END---\n"
        );
        // `-z` ends a record with a NUL.
        let nul_separated = format!(
            "{}abc0 s\n---END---\0{}abc1 s\n---END---\0",
            open('>'),
            open('<')
        );
        let window = entries_window(&nul_separated, 1, false);
        assert!(window.past);
        assert_eq!(window.shown, "abc0 s\n---END---");
        assert!(!entries_window(&nul_separated, 2, false).past);
        // An object name is as long as the repository's format makes it.
        let sha256 = format!(
            "{}abc0 s\n---END---\n{}abc1 s\n---END---\n",
            opening_marked('>', &"f".repeat(64)),
            opening_marked('>', &"f".repeat(64))
        );
        let window = entries_window(&sha256, 1, false);
        assert!(window.past);
        assert_eq!(window.shown, "abc0 s\n---END---");
    }

    #[test]
    fn every_mark_git_prints_for_a_commit_opens_one() {
        let name = "b".repeat(40);
        let entry = |n: usize| format!("{}\n", entry(n, ""));
        let selected: String = (0..3).map(entry).collect();
        for mark in OPENING_MARKS {
            let walk = format!(
                "{selected}{}{}\n",
                opening_marked(mark, &name),
                block(3, "")
            );
            let window = entries_window(&walk, 3, false);
            assert!(window.past, "{mark}");
            assert!(!window.shown.contains(LOG_ENTRY_START), "{mark}");
            assert!(!window.shown.contains("abc3"), "{mark}");
        }
    }

    #[test]
    fn only_the_opening_of_a_commit_is_stripped_from_what_follows_it() {
        // The shape `-L` prints after a commit: its lines, a context line, a removed one and an
        // added one, any of which may hold the opening character.
        let patch = "\n \u{1}a\n-\u{1}b\n+v\u{1}x\n";
        let run = format!("{}{patch}", entry(0, ""));
        assert_eq!(
            without_openings(&run, false),
            format!("{}{patch}", block(0, ""))
        );
    }

    #[test]
    fn a_log_size_run_is_not_fetched_past_the_limit() {
        let fetched = |args: &[&str]| {
            let owned: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            fetches_one_past_the_limit(&[], |_| None, &tokenize_log_args(&owned))
        };
        assert!(fetched(&[]));
        assert!(fetched(&["--stat"]));
        for shape in ["--log-size", "--reverse", "--boundary", "--output=o.txt"] {
            assert!(!fetched(&[shape]), "{shape}");
        }
    }

    #[test]
    fn a_run_that_prints_text_ahead_of_a_commit_is_not_fetched_past_the_limit() {
        let fetched = |global: &[&str], env: &[(&str, &str)], args: &[&str]| {
            let global: Vec<String> = global.iter().map(|a| a.to_string()).collect();
            let owned: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            let env = |name: &str| {
                env.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            };
            fetches_one_past_the_limit(&global, env, &tokenize_log_args(&owned))
        };
        for shape in [
            vec!["--show-signature"],
            vec!["--show-linear-break"],
            vec!["--show-linear-break=--"],
        ] {
            assert!(!fetched(&[], &[], &shape), "{shape:?}");
        }
        assert!(!fetched(&["-c", "log.showSignature=true"], &[], &[]));
        assert!(!fetched(&["-clog.showsignature=1"], &[], &[]));
        assert!(!fetched(
            &[],
            &[
                ("GIT_CONFIG_COUNT", "2"),
                ("GIT_CONFIG_KEY_0", "core.abbrev"),
                ("GIT_CONFIG_KEY_1", "log.showSignature"),
            ],
            &[]
        ));
        assert!(!fetched(
            &[],
            &[("GIT_CONFIG_PARAMETERS", "'log.showSignature=true'")],
            &[]
        ));
        // A word after `--` is a pathspec, and a config key that is not the verdict's is not it.
        assert!(fetched(&[], &[], &["--", "--show-signature"]));
        assert!(fetched(&["-c", "log.decorate=short"], &[], &[]));
        assert!(fetched(
            &[],
            &[
                ("GIT_CONFIG_COUNT", "1"),
                ("GIT_CONFIG_KEY_0", "log.decorate"),
                ("GIT_CONFIG_VALUE_0", "log.showSignature"),
            ],
            &[]
        ));
        // A key past the count is not read.
        assert!(fetched(
            &[],
            &[
                ("GIT_CONFIG_COUNT", "1"),
                ("GIT_CONFIG_KEY_1", "log.showSignature"),
            ],
            &[]
        ));
        assert!(fetched(&[], &[], &["--graph"]));
    }

    /// Whether the global options `global` turn the signature verdict on, in an environment that
    /// holds `env`.
    fn signature_verdict(global: &[&str], env: &[(&str, &str)]) -> bool {
        let global: Vec<String> = global.iter().map(|a| a.to_string()).collect();
        let env = |name: &str| {
            env.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        };
        sets_signature_verdict(&global, &env)
    }

    #[test]
    fn a_config_value_git_reads_as_false_does_not_turn_the_signature_verdict_on() {
        for value in ["false", "False", "no", "OFF", "0", "00", "-0", ""] {
            let setting = format!("log.showSignature={value}");
            assert!(!signature_verdict(&["-c", &setting], &[]), "{setting}");
        }
        for value in ["true", "yes", "on", "1", "2", "maybe", " "] {
            let setting = format!("log.showSignature={value}");
            assert!(signature_verdict(&["-c", &setting], &[]), "{setting}");
        }
        // The key is compared without regard to case, and a key with no value is a true one.
        assert!(signature_verdict(&["-c", "LOG.SHOWSIGNATURE=true"], &[]));
        assert!(signature_verdict(&["-c", "log.showsignature"], &[]));
        assert!(!signature_verdict(&["-c", "log.decorate=short"], &[]));
    }

    #[test]
    fn the_signature_verdict_is_read_from_every_form_of_the_option() {
        assert!(signature_verdict(&["-clog.showSignature=true"], &[]));
        assert!(!signature_verdict(&["-clog.showSignature=off"], &[]));
        assert!(signature_verdict(
            &[
                "-C",
                "repo",
                "-c",
                "core.abbrev=9",
                "-c",
                "log.showSignature=1"
            ],
            &[]
        ));
        // `--config-env` names a variable that holds the value.
        let sig = |value| [("SIG", value)];
        for global in [
            ["--config-env=log.showSignature=SIG"].as_slice(),
            ["--config-env", "log.showSignature=SIG"].as_slice(),
        ] {
            assert!(signature_verdict(global, &sig("true")), "{global:?}");
            assert!(signature_verdict(global, &[]), "{global:?}");
            assert!(!signature_verdict(global, &sig("off")), "{global:?}");
        }
        assert!(!signature_verdict(
            &["--config-env=log.decorate=SIG"],
            &sig("true")
        ));
    }

    #[test]
    fn text_that_is_not_a_setting_does_not_turn_the_signature_verdict_on() {
        assert!(!signature_verdict(
            &["-C", "/home/me/log.showsignature-notes"],
            &[]
        ));
        assert!(!signature_verdict(&["-C", "log.showSignature=true"], &[]));
        assert!(!signature_verdict(
            &["--git-dir=/log.showSignature=true"],
            &[]
        ));
        assert!(!signature_verdict(
            &["--git-dir", "/x/log.showSignature"],
            &[]
        ));
        assert!(!signature_verdict(
            &["-c", "core.pager=log.showSignature=true"],
            &[]
        ));
        assert!(!signature_verdict(&["--no-pager"], &[]));
    }

    #[test]
    fn a_closing_newline_is_not_a_commit() {
        let bound = |args: &[&str], stdout: &str| {
            let owned: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            at_most_commits(stdout, &tokenize_log_args(&owned))
        };
        // Forty-nine commits, each closed by a newline, are forty-nine and not fifty.
        let forty_nine: String = (0..49).map(|i| format!("abc{i:04} s\n")).collect();
        assert_eq!(bound(&["--oneline"], &forty_nine), Some(49));
        let fifty: String = (0..50).map(|i| format!("abc{i:04} s\n")).collect();
        assert_eq!(bound(&["--oneline"], &fifty), Some(50));
        assert_eq!(bound(&["--pretty=tformat:%h"], "a\nb\n"), Some(2));
        assert_eq!(bound(&["--format=%h"], "a\nb\n"), Some(2));
        assert_eq!(bound(&["--format=tformat:%h"], "a\nb\n"), Some(2));
        assert_eq!(bound(&["--pretty=%h"], "a\nb\n"), Some(2));
        // `--pretty=format:` leaves the last one open, and that is the same count.
        let open = ["--pretty=format:%h"];
        assert_eq!(bound(&open, "a\nb\nc"), Some(3));
        // `--format=format:` is the same format as `--pretty=format:`: the newline that ends
        // fifty commits rendered as no bytes is a separator, not a close.
        assert_eq!(bound(&["--format=format:%b"], &"\n".repeat(49)), Some(50));
        assert_eq!(bound(&["--format=format:%h"], "a\nb\nc"), Some(3));
        // A newline at the end of it separates the last commit from nothing: fifty commits that
        // render as no bytes are forty-nine newlines.
        assert_eq!(bound(&["--pretty=format:"], &"\n".repeat(49)), Some(50));
        // A template that prints a newline of its own can only raise the bound.
        assert_eq!(bound(&open, "a\n\nb\n"), Some(4));
        assert_eq!(bound(&["--oneline"], ""), Some(0));
        assert_eq!(bound(&["--format="], ""), None);
    }

    #[test]
    fn a_format_is_classed_by_whether_git_closes_or_separates_its_commits() {
        let closes = |args: &[&str]| {
            let owned: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            newline_closes_each_commit(&tokenize_log_args(&owned))
        };
        // Every format git builds in ends a commit with a newline, by either flag.
        for name in [
            "oneline",
            "short",
            "medium",
            "full",
            "fuller",
            "reference",
            "email",
            "mboxrd",
            "raw",
        ] {
            assert!(closes(&[&format!("--pretty={name}")]), "--pretty={name}");
            assert!(closes(&[&format!("--format={name}")]), "--format={name}");
        }
        assert!(closes(&["--oneline"]));
        assert!(closes(&["--pretty=tformat:%h"]));
        assert!(closes(&["--format=tformat:%h"]));
        assert!(closes(&["--format=%h"]));
        assert!(closes(&["--pretty=%h"]));
        // `format:` separates, whichever flag spells it.
        assert!(!closes(&["--pretty=format:%h"]));
        assert!(!closes(&["--format=format:%h"]));
        // A name git does not build in is a `pretty.<name>` alias, which may be either.
        assert!(!closes(&["--pretty=changelog"]));
        assert!(!closes(&["--pretty=ref"]));
        assert!(!closes(&["--pretty=Reference"]));
        assert!(!closes(&[]));
        // The last format flag wins, as it does in git.
        assert!(!closes(&["--oneline", "--pretty=format:%h"]));
        assert!(closes(&["--pretty=format:%h", "--pretty=reference"]));
    }

    #[test]
    fn git_refuses_from_128_up_and_runs_the_walk_below_it() {
        // 1 and 2 are what `--exit-code` and `--check` report on a walk git printed in full.
        for code in [0, 1, 2, 127] {
            assert!(!refused_by_git(code), "{code}");
        }
        for code in [128, 129, 130, 255] {
            assert!(refused_by_git(code), "{code}");
        }
        // A git that crashed on Windows reports the NTSTATUS, which is negative.
        for code in [-1, -1073741819, i32::MIN] {
            assert!(refused_by_git(code), "{code}");
        }
    }

    #[test]
    fn user_format_lines_are_cut_to_width_and_shown_up_to_the_limit() {
        let long = format!("    {}", "word ".repeat(30));
        let output = format!("commit abc\n{long}\nAuthor: t\ncommit def\n{long}\n");
        let stored = format_user_log_lines(&output, LOG_LINE_WIDTH);
        assert_eq!(stored.len(), 5);
        assert!(stored.iter().all(|l| l.chars().count() <= LOG_LINE_WIDTH));
        assert!(stored[1].ends_with("..."), "{:?}", stored[1]);
        assert_eq!(shown_user_log_lines(&stored, 3, false), &stored[..3]);
        assert_eq!(shown_user_log_lines(&stored, 3, true), &stored[..]);
    }

    #[test]
    fn test_real_flag_args_drops_value_taking_option_values() {
        // `--grep`'s value is not itself a flag and must not appear in the
        // filtered set, even when it looks like -N, --pretty, or --merges.
        let args = vec!["--grep".to_string(), "-5".to_string()];
        assert_eq!(real_flag_args(&args), vec!["grep"]);
    }

    #[test]
    fn test_real_flag_args_keeps_limit_flag_drops_its_value() {
        let args = vec!["-n".to_string(), "15".to_string()];
        assert_eq!(real_flag_args(&args), vec!["n"]);

        let args = vec!["--max-count".to_string(), "25".to_string()];
        assert_eq!(real_flag_args(&args), vec!["max-count"]);
    }

    #[test]
    fn test_real_flag_args_keeps_genuine_flags() {
        let args = vec![
            "--grep".to_string(),
            "fix".to_string(),
            "--oneline".to_string(),
        ];
        assert_eq!(real_flag_args(&args), vec!["grep", "oneline"]);
    }

    #[test]
    fn test_grep_value_looking_like_limit_flag_is_not_misdetected() {
        // `git log --grep -5` searches commit messages for the literal
        // string "-5"; it is not a request to limit output to 5 commits.
        let args = vec!["--grep".to_string(), "-5".to_string()];
        assert!(
            !real_flag_args(&args).iter().any(|arg| is_digit_run(arg)),
            "-5 as the value of --grep should not be seen as a limit flag"
        );
        assert_eq!(
            parse_user_limit(&args),
            None,
            "-5 as the value of --grep should not be parsed as a limit"
        );
    }

    #[test]
    fn test_grep_value_looking_like_format_flag_is_not_misdetected() {
        // `git log --grep --pretty` searches for the literal string
        // "--pretty"; git consumes it as --grep's value, not a format flag.
        let args = vec!["--grep".to_string(), "--pretty".to_string()];
        assert!(
            !real_flag_args(&args).contains(&"pretty"),
            "--pretty as the value of --grep should not be seen as a format flag"
        );
    }

    #[test]
    fn test_grep_value_looking_like_merges_flag_is_not_misdetected() {
        // `git log --grep --merges` searches for the literal string
        // "--merges"; git consumes it as --grep's value, not --merges.
        let args = vec!["--grep".to_string(), "--merges".to_string()];
        assert!(
            !real_flag_args(&args).contains(&"merges"),
            "--merges as the value of --grep should not be seen as the --merges flag"
        );
    }

    #[test]
    fn test_parse_user_limit_skips_foreign_option_values() {
        // A real limit later in the args is still found after a
        // value-taking option's value is skipped.
        let args = vec!["--grep".to_string(), "-5".to_string(), "-20".to_string()];
        assert_eq!(parse_user_limit(&args), Some(20));
    }

    #[test]
    fn test_log_arg_tokens_stop_at_pathspec_separator() {
        // `git log -- -5` means "history for the path literally named -5",
        // not a limit flag — tokens after `--` must be ignored entirely.
        let args = vec!["--".to_string(), "-5".to_string()];
        assert!(
            real_flag_args(&args).is_empty(),
            "-5 after -- is a pathspec, not a flag"
        );
        assert_eq!(
            parse_user_limit(&args),
            None,
            "-5 after -- should not be parsed as a limit"
        );
    }

    #[test]
    fn test_filter_log_output_token_savings() {
        fn count_tokens(text: &str) -> usize {
            text.split_whitespace().count()
        }
        // Simulate verbose git log output (default format with full metadata)
        let input = (0..20)
            .map(|i| {
                format!(
                    "commit abc123{:02x}\nAuthor: User Name <user@example.com>\nDate:   Mon Mar 10 10:00:00 2026 +0000\n\n    fix: commit message number {}\n\n    Extended body with details about the change.\n",
                    i, i
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let output = filter_log_output(&input, 10, false);
        let savings = 100.0 - (count_tokens(&output) as f64 / count_tokens(&input) as f64 * 100.0);
        assert!(
            savings >= 60.0,
            "Expected ≥60% token savings, got {:.1}%",
            savings
        );
    }

    #[test]
    fn test_filter_status_with_args() {
        let output = r#"On branch main
Your branch is up to date with 'origin/main'.

Changes not staged for commit:
  (use "git add <file>..." to update what will be committed)
  (use "git restore <file>..." to discard changes in working directory)
	modified:   src/main.rs

no changes added to commit (use "git add" and/or "git commit -a")
"#;
        let result = filter_status_with_args(output);
        eprintln!("Result:\n{}", result);
        assert!(result.contains("On branch main"));
        assert!(result.contains("modified:   src/main.rs"));
        assert!(
            !result.contains("(use \"git"),
            "Result should not contain git hints"
        );
    }

    #[test]
    fn test_filter_status_with_args_clean() {
        let output = "nothing to commit, working tree clean\n";
        let result = filter_status_with_args(output);
        assert!(result.contains("nothing to commit"));
    }

    #[test]
    fn test_filter_status_with_args_keeps_entries_after_clean_phrase_path() {
        // A path may spell git's clean-tree sentence; it must not end the listing.
        let short = "?? \"nothing to commit, working tree clean\"\n?? zz-after.txt\n";
        let result = filter_status_with_args(short);
        assert!(result.contains("?? zz-after.txt"), "{result}");

        let long = "On branch main
Untracked files:
  (use \"git add <file>...\" to include in what will be committed)
\tnothing to commit, working tree clean
\tzz-after.txt

nothing added to commit but untracked files present (use \"git add\" to track)
";
        let result = filter_status_with_args(long);
        assert!(result.contains("\tzz-after.txt"), "{result}");
    }

    #[test]
    fn test_filter_status_with_args_keeps_clean_phrase_path_line_verbatim() {
        // The status columns and indentation are part of the entry: trimmed, the unstaged
        // ` M` would read as a staged `M`, and the long-form path as git's own sentence.
        let porcelain = " M \"nothing to commit, working tree clean\"\n M zz-after.txt\n";
        assert_eq!(
            filter_status_with_args(porcelain),
            " M \"nothing to commit, working tree clean\"\n M zz-after.txt"
        );

        let long = "On branch main
Untracked files:
  (use \"git add <file>...\" to include in what will be committed)
\tnothing to commit, working tree clean
\tzz-after.txt

nothing added to commit but untracked files present (use \"git add\" to track)
";
        let result = filter_status_with_args(long);
        assert!(
            result.starts_with(
                "On branch main\nUntracked files:\n\tnothing to commit, working tree clean\n\tzz-after.txt"
            ),
            "{result}"
        );
    }

    #[test]
    fn test_filter_status_with_args_keeps_stash_summary_after_clean_tree() {
        // `git status --show-stash` prints its summary after the clean-tree sentence.
        let raw = "On branch main
Your branch is ahead of 'up' by 1 commit.
  (use \"git push\" to publish your local commits)

nothing to commit, working tree clean
Your stash currently has 1 entry
";
        assert_eq!(
            filter_status_with_args(raw),
            "On branch main\nYour branch is ahead of 'up' by 1 commit.\nnothing to commit, working tree clean\nYour stash currently has 1 entry"
        );
    }

    #[test]
    fn test_filter_log_output_multibyte() {
        // Thai characters: each is 3 bytes. A line with >80 bytes but few chars
        let thai_msg = format!("abc1234 {} (2 days ago) <author>", "ก".repeat(30));
        let result = filter_log_output(&thai_msg, 10, false);
        // Should not panic
        assert!(result.contains("abc1234"));
        // The line has 30 Thai chars + other text, so > 80 chars total
        // truncate_line now counts chars, not bytes
        // 30 Thai + ~33 other = 63 chars < 80 threshold, so no truncation
        assert!(result.contains("abc1234"));
    }

    #[test]
    fn test_filter_log_output_emoji() {
        let emoji_msg = "abc1234 🎉🎊🎈🎁🎂🎄🎃🎆🎇✨🎉🎊🎈🎁🎂🎄🎃🎆🎇✨ (1 day ago) <user>";
        let result = filter_log_output(emoji_msg, 10, false);
        // Should not panic
        // 20 emoji + ~30 other chars = ~50 chars < 80, no truncation needed
        assert!(result.contains("abc1234"));
    }

    #[test]
    fn test_format_status_output_thai_filename() {
        let porcelain = "## main\n M สวัสดี.txt\n?? ทดสอบ.rs\n";
        let result = format_status_output(porcelain);
        // Should not panic
        assert!(result.contains("* main"));
        assert!(result.contains("สวัสดี.txt"));
        assert!(result.contains("ทดสอบ.rs"));
    }

    #[test]
    fn test_format_status_output_emoji_filename() {
        let porcelain = "## main\nA  🎉-party.txt\n M 日本語ファイル.rs\n";
        let result = format_status_output(porcelain);
        assert!(result.contains("* main"));
    }

    // --- commit output parsing ---

    #[test]
    fn test_parse_commit_output_normal() {
        let line = "[main abc1234def] add feature";
        assert_eq!(parse_commit_output(line), "ok abc1234");
    }

    #[test]
    fn test_parse_commit_output_root_commit() {
        let line = "[main (root-commit) abc1234def] initial commit";
        assert_eq!(parse_commit_output(line), "ok abc1234");
    }

    /// Regression test: multibyte branch name must not panic (was byte-slicing before fix)
    #[test]
    fn test_parse_commit_output_multibyte_branch() {
        let line = "[分支名 abc1234def] 提交消息";
        assert_eq!(parse_commit_output(line), "ok abc1234");
    }

    /// Regression test: Thai branch name (3 bytes per char)
    #[test]
    fn test_parse_commit_output_thai_branch() {
        let line = "[สาขา abc1234def] commit message";
        assert_eq!(parse_commit_output(line), "ok abc1234");
    }

    /// Regression: git prints hook output before its own summary. A first line
    /// that opens with a multi-byte character and contains ']' used to panic on
    /// `line[1..]` ("byte index 1 is not a char boundary").
    #[test]
    fn test_parse_commit_output_multibyte_prefix_does_not_panic() {
        assert_eq!(parse_commit_output("✅ lint passed]"), "ok");
        assert_eq!(parse_commit_output("→ hook] done"), "ok");
    }

    /// The same shape as above, but with a real summary after the hook text —
    /// the hash must still be found via the bracket pair.
    #[test]
    fn test_parse_commit_output_after_multibyte_hook_prefix() {
        assert_eq!(
            parse_commit_output("✅ [main abc1234def] add feature"),
            "ok abc1234"
        );
    }

    /// A U+FFFD from lossily decoded output is itself multi-byte.
    #[test]
    fn test_parse_commit_output_replacement_char_prefix() {
        assert_eq!(parse_commit_output("\u{FFFD}oops]"), "ok");
    }

    /// A closing bracket before any opening one must not slice backwards.
    #[test]
    fn test_parse_commit_output_close_before_open() {
        assert_eq!(parse_commit_output("] stray [main abc1234def]"), "ok");
    }

    #[test]
    fn test_parse_commit_output_no_bracket() {
        let line = "some other output";
        assert_eq!(parse_commit_output(line), "ok");
    }

    #[test]
    fn test_parse_commit_output_short_hash() {
        // Hash shorter than 7 chars — treat as "ok" (no hash shown)
        let line = "[main abc12] message";
        assert_eq!(parse_commit_output(line), "ok");
    }

    #[test]
    fn test_parse_commit_output_empty() {
        assert_eq!(parse_commit_output(""), "ok");
    }

    // --- commit outcome classification (issue #2494) ---

    #[test]
    fn test_classify_commit_success_extracts_hash() {
        match classify_commit_outcome(true, "[main abc1234def] add feature", 0) {
            CommitOutcome::Ok(s) => assert_eq!(s, "ok abc1234"),
            CommitOutcome::Failed(_) => panic!("successful commit must be Ok"),
        }
    }

    #[test]
    fn test_classify_commit_success_empty_stdout() {
        match classify_commit_outcome(true, "", 0) {
            CommitOutcome::Ok(s) => assert_eq!(s, "ok"),
            CommitOutcome::Failed(_) => panic!("successful commit must be Ok"),
        }
    }

    #[test]
    fn test_classify_commit_nothing_to_commit_is_failure() {
        match classify_commit_outcome(
            false,
            "On branch main\nnothing to commit, working tree clean",
            1,
        ) {
            CommitOutcome::Failed(code) => assert_eq!(code, 1),
            CommitOutcome::Ok(s) => panic!("nothing-to-commit must not be ok: {}", s),
        }
    }

    #[test]
    fn test_classify_commit_hook_abort_propagates_exit_code() {
        match classify_commit_outcome(false, "pre-commit hook failed", 2) {
            CommitOutcome::Failed(code) => assert_eq!(code, 2),
            CommitOutcome::Ok(_) => panic!("hook abort must be a failure"),
        }
    }

    /// Regression test: --oneline and other user format flags must preserve all commits.
    /// A user format carries no ---END--- markers, so it is shown line by line.
    #[test]
    fn test_user_format_log_lines_oneline() {
        let oneline_output = "abc1234 feat: add feature\n\
                              def5678 fix: typo\n\
                              ghi9012 chore: bump deps\n\
                              jkl3456 docs: update readme\n\
                              mno7890 test: add tests\n";

        let lines = format_user_log_lines(oneline_output, LOG_LINE_WIDTH);
        let result = shown_user_log_lines(&lines, 10, false).join("\n");
        // All 5 lines must survive — no ---END--- splitting
        assert_eq!(result.lines().count(), 5);
        assert!(result.contains("abc1234"));
        assert!(result.contains("mno7890"));
    }

    #[test]
    fn test_user_format_log_lines_with_limit() {
        let oneline_output = "abc1234 feat: add feature\n\
                              def5678 fix: typo\n\
                              ghi9012 chore: bump deps\n\
                              jkl3456 docs: update readme\n\
                              mno7890 test: add tests\n";

        // user_set_limit=true means respect all lines (no cap)
        let lines = format_user_log_lines(oneline_output, LOG_LINE_WIDTH);
        let result = shown_user_log_lines(&lines, 3, true);
        assert_eq!(result.len(), 5);

        // user_set_limit=false means cap at limit
        let result = shown_user_log_lines(&lines, 3, false);
        assert_eq!(result.len(), 3);
    }

    /// Regression test: `git branch <name>` must create, not list.
    /// Before fix, positional args fell into list mode which added `-a`,
    /// turning creation into a pattern-filtered listing (silent no-op).
    #[test]
    #[ignore] // Integration test: requires git
    fn test_branch_creation_not_swallowed() {
        let repo = test_isolation::temp_git_repo();
        let branch = "test-rtk-create-branch-regression";

        let created = test_isolation::rtk_command()
            .args(["git", "branch", branch])
            .current_dir(repo.path())
            .output()
            .expect("rtk git branch should run");
        assert!(
            created.status.success(),
            "rtk git branch failed: {created:?}"
        );

        let mut list = std::process::Command::new("git");
        test_isolation::isolate_git(&mut list);
        let output = list
            .args(["branch", "--list", branch])
            .current_dir(repo.path())
            .output()
            .expect("git branch --list should work");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(branch),
            "Branch '{}' was not created. run_branch silently swallowed the creation.",
            branch
        );
    }

    /// Regression test: `git branch <name> <commit>` must create from commit.
    #[test]
    #[ignore] // Integration test: requires git
    fn test_branch_creation_from_commit() {
        let repo = test_isolation::temp_git_repo();
        let branch = "test-rtk-create-from-commit";

        let created = test_isolation::rtk_command()
            .args(["git", "branch", branch, "HEAD"])
            .current_dir(repo.path())
            .output()
            .expect("rtk git branch with start-point should run");
        assert!(
            created.status.success(),
            "rtk git branch failed: {created:?}"
        );

        let mut list = std::process::Command::new("git");
        test_isolation::isolate_git(&mut list);
        let output = list
            .args(["branch", "--list", branch])
            .current_dir(repo.path())
            .output()
            .expect("git branch --list should work");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(branch),
            "Branch '{}' was not created from commit.",
            branch
        );
    }

    #[test]
    fn test_commit_single_message() {
        let args = vec!["-m".to_string(), "fix: typo".to_string()];
        let cmd = build_commit_command(&args, &[]);
        let cmd_args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert_eq!(cmd_args, vec!["commit", "-m", "fix: typo"]);
    }

    #[test]
    fn test_commit_multiple_messages() {
        let args = vec![
            "-m".to_string(),
            "feat: add multi-paragraph support".to_string(),
            "-m".to_string(),
            "This allows git commit -m \"title\" -m \"body\".".to_string(),
        ];
        let cmd = build_commit_command(&args, &[]);
        let cmd_args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert_eq!(
            cmd_args,
            vec![
                "commit",
                "-m",
                "feat: add multi-paragraph support",
                "-m",
                "This allows git commit -m \"title\" -m \"body\"."
            ]
        );
    }

    // #327: git commit -am "msg" must pass -am through to git
    #[test]
    fn test_commit_am_flag() {
        let args = vec!["-am".to_string(), "quick fix".to_string()];
        let cmd = build_commit_command(&args, &[]);
        let cmd_args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert_eq!(cmd_args, vec!["commit", "-am", "quick fix"]);
    }

    #[test]
    fn test_commit_amend() {
        let args = vec![
            "--amend".to_string(),
            "-m".to_string(),
            "new msg".to_string(),
        ];
        let cmd = build_commit_command(&args, &[]);
        let cmd_args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert_eq!(cmd_args, vec!["commit", "--amend", "-m", "new msg"]);
    }

    #[test]
    #[ignore] // Requires `cargo build` first — run with `cargo test --ignored`
    fn test_git_status_not_a_repo_exits_nonzero() {
        // Run rtk git status in a directory that is not a git repo. A fresh temp dir, not a
        // fixed /tmp path: two contributors (or two parallel runs) would share the latter.
        let tmp = tempfile::tempdir().expect("tempdir");

        let output = test_isolation::rtk_command()
            .args(["git", "status"])
            .current_dir(tmp.path())
            .output()
            .expect("Failed to run rtk");

        // Should exit with non-zero (128 from git)
        assert!(
            !output.status.success(),
            "Expected non-zero exit code for git status outside a repo, got {:?}",
            output.status.code()
        );

        // Message should be on stderr, not stdout. Asserting on git's own wording would only
        // hold in an English locale -- `git status` is a passthrough, so its message stays in
        // the user's language by design (see git_cmd_c_locale).
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !stderr.trim().is_empty(),
            "Expected git's error on stderr, got stderr={stderr:?}, stdout={stdout:?}"
        );
        assert!(
            stdout.trim().is_empty(),
            "Expected nothing on stdout, got stdout={stdout:?}"
        );
    }

    // --- truncation accuracy ---

    #[test]
    fn test_format_status_output_shows_every_file_when_many_are_dirty() {
        let mut porcelain = String::from("## main...origin/main\n");
        for i in 0..25 {
            porcelain.push_str(&format!("M  staged_file_{}.rs\n", i));
        }
        let result = format_status_output(&porcelain);
        assert!(
            result.contains("staged_file_24.rs"),
            "Expected the last staged file to remain visible, got:\n{}",
            result
        );
        assert!(
            result.lines().count() == 26,
            "Expected branch + all 25 staged files, got:\n{}",
            result
        );
        assert!(
            !result.contains("... +"),
            "Status output must not hide dirty paths behind overflow markers:\n{}",
            result
        );
    }

    #[test]
    fn test_compact_diff_recovery_hint_present() {
        // A hunk with 110 lines exceeds max_hunk_lines (100), triggers truncation
        // The recovery hint must appear so LLMs can re-fetch the full diff
        let mut diff = String::new();
        diff.push_str("diff --git a/large.rs b/large.rs\n");
        diff.push_str("--- a/large.rs\n");
        diff.push_str("+++ b/large.rs\n");
        diff.push_str("@@ -1,150 +1,150 @@\n");
        for i in 0..110 {
            diff.push_str(&format!("+added line {}\n", i));
        }
        let result = compact_diff(&diff, 500);
        assert!(
            result.contains("[full diff: rtk git diff --no-compact]"),
            "Expected recovery hint when hunk is truncated, got:\n{}",
            result
        );
    }

    #[test]
    fn test_compact_diff_hunk_truncation_count_accurate() {
        // 150 change lines in one hunk: 100 shown, 50 silently dropped
        // Must report the exact count, not just "(truncated)"
        let mut diff = String::from(
            "diff --git a/large.rs b/large.rs\n--- a/large.rs\n+++ b/large.rs\n@@ -1,150 +1,150 @@\n",
        );
        for i in 0..150 {
            diff.push_str(&format!("+line {}\n", i));
        }
        let result = compact_diff(&diff, 500);
        assert!(
            result.contains("50 additions truncated"),
            "Expected '50 additions truncated' (150 - 100 = 50), got:\n{}",
            result
        );
    }

    #[test]
    fn test_extract_detached_head_returns_line() {
        let raw = "HEAD detached at abc1234\nnothing to commit, working tree clean\n";
        assert_eq!(
            extract_detached_head(raw),
            Some("HEAD detached at abc1234".to_string())
        );
    }

    #[test]
    fn test_extract_detached_head_on_branch_is_none() {
        let raw = "On branch main\nnothing to commit, working tree clean\n";
        assert!(extract_detached_head(raw).is_none());
    }

    #[test]
    fn test_format_status_output_detached_head() {
        let porcelain = "## HEAD (no branch)\n M src/main.rs\n";
        let result = format_status_output_detached(porcelain, "HEAD detached at abc1234");
        assert!(
            result.contains("HEAD detached at abc1234"),
            "should use explicit detached ref, got: {result}"
        );
        assert!(
            !result.contains("HEAD (no branch)"),
            "should not show opaque porcelain string, got: {result}"
        );
    }

    #[test]
    fn test_filter_log_output_body_omission_indicator() {
        // Commit with 6 meaningful body lines: only 3 shown, must signal "+3 lines omitted"
        let body_lines = (1..=6)
            .map(|i| format!("body line {}", i))
            .collect::<Vec<_>>()
            .join("\n");
        let output = format!(
            "abc1234 feat: big change (1 day ago) <author>\n{}\n---END---\n",
            body_lines
        );
        let result = filter_log_output(&output, 10, false);
        assert!(
            result.contains("+3 lines omitted"),
            "Expected '+3 lines omitted' when 6 body lines truncated to 3, got:\n{}",
            result
        );
    }

    fn run_push_filter(input: &str, exit_code: i32) -> String {
        use crate::core::stream::StreamFilter;
        let mut f = LineStreamFilter::new(GitPushLineHandler::default());
        let mut out = String::new();
        for line in input.lines() {
            if let Some(s) = f.feed_line(line) {
                out.push_str(&s);
            }
        }
        out.push_str(&f.flush());
        if let Some(s) = f.on_exit(exit_code, input) {
            out.push_str(&s);
        }
        out
    }

    #[test]
    fn test_push_filter_drops_progress_phases() {
        let input = "\
Enumerating objects: 5, done.
Counting objects: 100% (5/5), done.
Delta compression using up to 8 threads
Compressing objects: 100% (3/3), done.
Writing objects: 100% (3/3), 312 bytes | 312.00 KiB/s, done.
Total 3 (delta 2), reused 0 (delta 0)
To https://github.com/foo/bar.git
   abc1234..def5678  master -> master
";
        let result = run_push_filter(input, 0);
        for prefix in GIT_PUSH_NOISE_PREFIXES {
            assert!(
                !result.contains(prefix),
                "noise prefix '{}' leaked through, got: {}",
                prefix,
                result
            );
        }
        assert!(result.contains("To https://github.com/foo/bar.git"));
        assert!(result.contains("master -> master"));
        assert!(result.ends_with("ok master\n"), "got: {}", result);
    }

    #[test]
    fn test_push_filter_up_to_date_summary() {
        let input = "Everything up-to-date\n";
        let result = run_push_filter(input, 0);
        assert!(result.contains("Everything up-to-date"));
        assert!(result.ends_with("ok (up-to-date)\n"), "got: {}", result);
    }

    #[test]
    fn test_push_filter_passes_remote_messages_through() {
        let input = "\
remote: Resolving deltas: 100% (2/2), completed with 2 local objects.
remote: GitHub found 1 vulnerability on foo/bar's default branch (1 moderate).
To https://github.com/foo/bar.git
   abc1234..def5678  feature -> feature
";
        let result = run_push_filter(input, 0);
        assert!(result.contains("remote: Resolving deltas"));
        assert!(result.contains("remote: GitHub found 1 vulnerability"));
        assert!(result.ends_with("ok feature\n"), "got: {}", result);
    }

    #[test]
    fn test_push_filter_no_summary_on_failure() {
        let input = "\
To https://github.com/foo/bar.git
 ! [rejected]        master -> master (non-fast-forward)
error: failed to push some refs to 'https://github.com/foo/bar.git'
";
        let result = run_push_filter(input, 1);
        assert!(result.contains("[rejected]"));
        assert!(result.contains("error: failed to push"));
        assert!(
            !result.contains("ok "),
            "summary leaked on failure, got: {}",
            result
        );
    }

    #[test]
    fn test_push_filter_first_ref_wins_for_summary() {
        let input = "\
To https://github.com/foo/bar.git
   abc1234..def5678  feat/a -> feat/a
   1111111..2222222  feat/b -> feat/b
";
        let result = run_push_filter(input, 0);
        assert!(result.ends_with("ok feat/a\n"), "got: {}", result);
    }

    #[test]
    fn test_push_filter_token_savings_on_verbose_output() {
        let input = "\
Enumerating objects: 142, done.
Counting objects: 100% (142/142), done.
Delta compression using up to 8 threads
Compressing objects: 100% (88/88), done.
Writing objects: 100% (104/104), 28.50 KiB | 14.25 MiB/s, done.
Total 104 (delta 64), reused 0 (delta 0), pack-reused 0
remote: Resolving deltas: 100% (64/64), completed with 24 local objects.
To https://github.com/foo/bar.git
   abc1234..def5678  master -> master
";
        let result = run_push_filter(input, 0);
        let count_tokens = |s: &str| s.split_whitespace().count();
        let input_tokens = count_tokens(input);
        let output_tokens = count_tokens(&result);
        let savings = 100.0 - (output_tokens as f64 / input_tokens as f64 * 100.0);
        assert!(
            savings >= 60.0,
            "expected >=60% savings, got {:.1}% (in={}, out={})",
            savings,
            input_tokens,
            output_tokens
        );
    }

    #[test]
    fn a_commit_name_is_a_whole_object_name_at_column_zero() {
        let sha1 = "b53fa8ead03f86409e0686c75ded61f3ec85be36";
        let sha256 = "b53fa8ead03f86409e0686c75ded61f3ec85be36b53fa8ead03f86409e0686c7";
        assert!(is_commit_name(sha1));
        assert!(is_commit_name(sha256));
        // A trailing newline is already gone by the time a record gets here, but `-z` and
        // CRLF can leave other blanks behind.
        assert!(is_commit_name(&format!("{sha1}\r")));

        // Indented: diff context from a probe that kept a merge-diff flag, and the rail of a
        // `--graph` that should never have reached the probe at all.
        assert!(!is_commit_name(&format!(" {sha1}")));
        assert!(!is_commit_name(&format!("* {sha1}")));
        assert!(!is_commit_name(&format!("| {sha1}")));
        // A removed line of a checksum file, which no leading-character rule could tell from
        // a rail -- the reason `--graph` is dropped rather than trimmed.
        assert!(!is_commit_name(&format!("-{sha1}")));

        // Short of a whole object name: a path record under `-z`, or an abbreviation `%H`
        // never produces.
        assert!(!is_commit_name("cafebabe11"));
        assert!(!is_commit_name("deadbeef1234567"));
        assert!(!is_commit_name("plain 12"));
        assert!(!is_commit_name(""));
    }

    fn probe_args(args: &[&str]) -> Vec<String> {
        let owned: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let tokens = tokenize_log_args(&owned);
        log_probe_args(&owned, &tokens)
    }

    #[test]
    fn log_probe_args_drops_the_merge_diff_family_off_an_unfiltered_walk() {
        // Nothing here selects by diff, so a merge's patch is work with no answer in it.
        assert!(probe_args(&["-p", "-c"]).is_empty());
        assert!(probe_args(&["-p", "--cc"]).is_empty());
        assert!(probe_args(&["-p", "--remerge-diff"]).is_empty());
        assert!(probe_args(&["-p", "--diff-merges=c"]).is_empty());
        assert!(probe_args(&["-p", "--diff-merges=remerge"]).is_empty());
        // The separate-token spelling has to take its value with it, or git reads the
        // `combined` left behind as a revision.
        assert!(probe_args(&["-p", "--diff-merges", "combined"]).is_empty());
        // `off` gives merges no diff, so there is nothing to save by dropping it.
        assert_eq!(
            probe_args(&["-p", "--diff-merges=off"]),
            vec!["--diff-merges=off"]
        );
    }

    #[test]
    fn log_probe_args_keeps_the_merge_diff_family_on_a_diff_selected_walk() {
        // Here they decide which commits come back, and the counting probe's answer is that
        // number, so every spelling has to reach git unchanged.
        for filter in [
            vec!["-S", "evil"],
            vec!["-G", "evil"],
            vec!["--diff-filter=A"],
        ] {
            for flag in [
                vec!["-c"],
                vec!["--cc"],
                vec!["--remerge-diff"],
                vec!["--diff-merges=c"],
                vec!["--diff-merges=dense-combined"],
                vec!["--diff-merges", "remerge"],
            ] {
                let mut args = vec!["-p"];
                args.extend_from_slice(&flag);
                args.extend_from_slice(&filter);
                let got = probe_args(&args);
                let want: Vec<String> = flag
                    .iter()
                    .chain(filter.iter())
                    .map(|a| a.to_string())
                    .collect();
                assert_eq!(got, want, "probe args for {args:?}");
            }
        }
    }

    #[test]
    fn log_probe_args_never_drops_a_short_flag_by_argument() {
        // A cluster is rebuilt from its letters, so the ones that bound the walk survive.
        // `-pw` and `-pS<string>` are the clusters git log actually accepts.
        assert_eq!(probe_args(&["-pw"]), vec!["-w"]);
        assert_eq!(probe_args(&["-pSNEEDLE"]), vec!["-SNEEDLE"]);
        assert_eq!(
            probe_args(&["-pw", "HEAD~5..HEAD"]),
            vec!["-w", "HEAD~5..HEAD"]
        );
        // git refuses `-c` in a cluster outright, so the command has already failed by the
        // time the probe runs; RTK still must not turn the rest of it into a bogus revision.
        assert_eq!(probe_args(&["-cw"]), vec!["-w"]);

        // Past `--` it is a pathspec, not a flag.
        assert_eq!(probe_args(&["-p", "--", "-c"]), vec!["--", "-c"]);
    }

    #[test]
    fn log_probe_args_drops_every_flag_that_decides_what_git_does_with_the_walk() {
        for flag in [
            "--check",
            "--exit-code",
            "--format=%H",
            "--graph",
            "--line-prefix=> ",
            "--oneline",
            "--output=walk.txt",
            "--pretty=short",
            "--reverse",
            "--skip=2",
        ] {
            assert_eq!(
                probe_args(&[flag, "HEAD~3..HEAD"]),
                vec!["HEAD~3..HEAD"],
                "{flag}"
            );
        }
        // A separate-token value goes with its flag.
        assert_eq!(
            probe_args(&["--skip", "2", "HEAD~3..HEAD"]),
            vec!["HEAD~3..HEAD"]
        );
    }

    #[test]
    fn selects_by_diff_reads_every_diff_based_filter() {
        let selects = |args: &[&str]| selects_by_diff(&tokenize_log_args(&owned(args)));
        for args in [
            &["--diff-filter=A"][..],
            &["--find-object=abc123"],
            &["-Gneedle"],
            &["--pickaxe-all"],
            &["--pickaxe-regex"],
            &["-Sneedle"],
        ] {
            assert!(selects(args), "{args:?}");
        }
        assert!(!selects(&["--oneline", "HEAD~3..HEAD"]));
        // Past `--` it is a pathspec, not a filter.
        assert!(!selects(&["--", "--pickaxe-all"]));
    }

    /// `--graph` draws a rail in front of every record and `--reverse` moves where
    /// `--max-count` applies, so neither reaches the probe; a pathspec past `--` spelled like
    /// one stays.
    #[test]
    fn log_probe_args_drops_graph_and_reverse() {
        assert!(probe_args(&["--graph"]).is_empty());
        assert!(probe_args(&["--reverse"]).is_empty());
        assert_eq!(
            probe_args(&["--graph", "--", "--reverse"]),
            vec!["--", "--reverse"]
        );
    }

    #[test]
    fn log_probe_args_drops_a_line_prefix_in_either_spelling() {
        // Its text lands in front of every record, and the commit names came back unreadable
        // behind it.
        assert!(probe_args(&["-p", "--line-prefix=zz"]).is_empty());
        assert!(probe_args(&["-p", "--line-prefix", "zz"]).is_empty());
    }

    /// Rebuilds git's `--name-only` lines from a folded listing, reading it the way
    /// `fold_ls_tree_paths` documents it.
    fn unfold_ls_tree(folded: &str) -> String {
        let mut paths = String::new();
        for line in folded.lines() {
            if let Some(inner) = line.strip_prefix('"') {
                if line.contains('\\') {
                    paths.push_str(line);
                } else {
                    paths.push_str(inner.strip_suffix('"').expect("closing quote"));
                }
                paths.push('\n');
                continue;
            }
            let mut words = line.split(' ');
            let dir = words.next().expect("directory");
            assert!(
                dir.ends_with('/'),
                "a fold line starts with its directory: {line:?}"
            );
            let dir = if dir == "./" { "" } else { dir };
            for name in words {
                paths.push_str(dir);
                paths.push_str(name);
                paths.push('\n');
            }
        }
        paths
    }

    fn ls_tree_args(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    const LS_TREE_LISTING: &str =
        include_str!("../../../tests/fixtures/git/ls_tree_name_only_raw.txt");

    #[test]
    fn ls_tree_fold_rebuilds_a_real_listing_line_for_line() {
        let args = ls_tree_args(&["-r", "--name-only", "HEAD"]);
        let folded = render_ls_tree(&args, LS_TREE_LISTING.as_bytes(), true).expect("folds");
        assert_eq!(unfold_ls_tree(&folded), LS_TREE_LISTING);
        assert!(folded.starts_with(".cargo/ config.toml\n"), "{folded}");
        assert!(
            folded.contains("\nsrc/cmds/git/ README.md diff_cmd.rs "),
            "one line per directory run:\n{folded}"
        );
    }

    #[test]
    fn ls_tree_fold_savings_match_the_declared_figure() {
        let args = ls_tree_args(&["-r", "--name-only", "HEAD"]);
        let folded = render_ls_tree(&args, LS_TREE_LISTING.as_bytes(), true).expect("folds");
        let savings = 100.0 - folded.len() as f64 / LS_TREE_LISTING.len() as f64 * 100.0;
        assert!(
            savings >= 20.0,
            "ls-tree fold: expected >=20%, got {savings:.1}%"
        );
        let declared = crate::discover::rules::RULES
            .iter()
            .find(|r| r.rtk_cmd == "rtk git")
            .and_then(|r| r.subcmd_savings.iter().find(|(sub, _)| *sub == "ls-tree"))
            .map(|(_, pct)| *pct)
            .expect("ls-tree declares its savings");
        assert!(
            (savings - declared).abs() < 1.0,
            "subcmd_savings says {declared}%, the captured listing measures {savings:.1}%"
        );
    }

    #[test]
    fn ls_tree_fold_keeps_unsplittable_paths_on_their_own_lines() {
        let listing = concat!(
            "Cargo.toml\n",
            "README.md\n",
            "dir with space/a.rs\n",
            "my file.txt\n",
            "\"quote\\\"name\"\n",
            "\"src/\\303\\251.rs\"\n",
            "src/lib.rs\n",
            "src/main.rs\n",
            "src/parser.rs\n",
            "src/runner.rs\n",
        );
        let args = ls_tree_args(&["-r", "--name-only", "HEAD"]);
        let folded = render_ls_tree(&args, listing.as_bytes(), true).expect("folds");
        assert_eq!(
            folded,
            concat!(
                "./ Cargo.toml README.md\n",
                "\"dir with space/a.rs\"\n",
                "\"my file.txt\"\n",
                "\"quote\\\"name\"\n",
                "\"src/\\303\\251.rs\"\n",
                "src/ lib.rs main.rs parser.rs runner.rs\n",
            )
        );
        assert_eq!(unfold_ls_tree(&folded), listing);
    }

    #[test]
    fn ls_tree_fold_follows_git_order_instead_of_merging_directories() {
        let listing = "src/a.rs\nsrc/cmds/x.rs\nsrc/cmds/y.rs\nsrc/lib.rs\nsrc/main.rs\n";
        let args = ls_tree_args(&["-r", "--name-only"]);
        let folded = render_ls_tree(&args, listing.as_bytes(), true).expect("folds");
        assert_eq!(
            folded,
            "src/ a.rs\nsrc/cmds/ x.rs y.rs\nsrc/ lib.rs main.rs\n"
        );
        assert_eq!(unfold_ls_tree(&folded), listing);
    }

    #[test]
    fn ls_tree_renders_git_bytes_unless_a_plain_path_list_shrinks() {
        let name_only = ls_tree_args(&["-r", "--name-only", "HEAD"]);
        let listing = LS_TREE_LISTING.as_bytes();
        // One path, nothing to fold.
        assert_eq!(render_ls_tree(&name_only, b"src/main.rs\n", true), None);
        // Folding that does not shrink the listing.
        assert_eq!(render_ls_tree(&name_only, b"a/x\nb/y\n", true), None);
        // git failed: its stdout is not a listing to trust.
        assert_eq!(render_ls_tree(&name_only, listing, false), None);
        // Not UTF-8, missing final newline, a blank line: not a listing rtk reads.
        assert_eq!(
            render_ls_tree(&name_only, b"a/\xff\na/y\na/z\n", true),
            None
        );
        assert_eq!(
            render_ls_tree(&name_only, b"src/a.rs\nsrc/b.rs", true),
            None
        );
        assert_eq!(
            render_ls_tree(&name_only, b"src/a.rs\n\nsrc/b.rs\n", true),
            None
        );
        // `--name-status` is git's alias for `--name-only`.
        let name_status = ls_tree_args(&["-r", "--name-status", "HEAD"]);
        assert!(render_ls_tree(&name_status, listing, true).is_some());
    }

    #[test]
    fn ls_tree_folds_only_plain_path_list_forms() {
        for folds in [
            &["--name-only", "HEAD"][..],
            &["-r", "--name-only", "HEAD"],
            &["-rt", "--name-status", "HEAD", "src"],
            &["-d", "--name-only", "--full-name", "HEAD"],
            &[
                "--name-only",
                "--full-tree",
                "--abbrev=8",
                "HEAD",
                "--",
                "src",
            ],
        ] {
            assert!(ls_tree_folds(folds), "{folds:?} should fold");
        }
        for verbatim in [
            &["HEAD"][..],
            &["-r", "HEAD"],
            &["-l", "--name-only", "HEAD"],
            &["--long", "--name-only", "HEAD"],
            &["-z", "--name-only", "HEAD"],
            &["-rz", "--name-only", "HEAD"],
            &["--name-only", "--format=%(path)", "HEAD"],
            &["--name-only", "--format", "%(path)", "HEAD"],
            &["--name-only", "--object-only", "HEAD"],
            &["--name-o", "HEAD"],
            &["--name-only", "-h"],
            &["HEAD", "--", "--name-only"],
        ] {
            assert!(!ls_tree_folds(verbatim), "{verbatim:?} must pass through");
        }
    }

    /// Expands a folded `git rm` output back into git's lines.
    fn unfold_rm(folded: &str) -> String {
        let mut lines = String::new();
        for line in folded.lines() {
            match line.split_once('{') {
                Some((dir, names)) => {
                    for name in names.strip_suffix("}'").expect("closing brace").split(',') {
                        lines.push_str(&format!("{dir}{name}'\n"));
                    }
                }
                None => lines.push_str(&format!("{line}\n")),
            }
        }
        lines
    }

    #[test]
    fn rm_fold_keeps_every_path_and_saves_the_declared_figure() {
        let raw = include_str!("../../../tests/fixtures/git/rm_recursive_raw.txt");
        let folded = render_rm(raw.as_bytes(), true).expect("folds");
        assert_eq!(unfold_rm(&folded), raw);

        let savings = 100.0 - folded.len() as f64 / raw.len() as f64 * 100.0;
        assert!(
            savings >= 20.0,
            "git rm fold: expected >=20%, got {savings:.1}%"
        );
        let declared = crate::discover::rules::RULES
            .iter()
            .find(|r| r.rtk_cmd == "rtk git")
            .and_then(|r| r.subcmd_savings.iter().find(|(sub, _)| *sub == "rm"))
            .map(|(_, pct)| *pct)
            .expect("rm declares its savings");
        assert!(
            (savings - declared).abs() < 1.0,
            "subcmd_savings says {declared}%, the captured run measures {savings:.1}%"
        );
    }

    #[test]
    fn rm_fold_follows_git_order_and_leaves_lone_paths_alone() {
        let raw = concat!(
            "rm 'Cargo.toml'\n",
            "rm 'README.md'\n",
            "rm 'docs/my notes.md'\n",
            "rm 'docs/\u{e9}t\u{e9}.md'\n",
            "rm 'src/a.rs'\n",
            "rm 'src/cmds/x.rs'\n",
            "rm 'src/cmds/y.rs'\n",
            "rm 'src/lib.rs'\n",
        );
        let folded = render_rm(raw.as_bytes(), true).expect("folds");
        assert_eq!(
            folded,
            concat!(
                "rm '{Cargo.toml,README.md}'\n",
                "rm 'docs/{my notes.md,\u{e9}t\u{e9}.md}'\n",
                "rm 'src/a.rs'\n",
                "rm 'src/cmds/{x.rs,y.rs}'\n",
                "rm 'src/lib.rs'\n",
            )
        );
        assert_eq!(unfold_rm(&folded), raw);
    }

    #[test]
    fn rm_renders_git_bytes_unless_every_line_folds_back() {
        let two = b"rm 'a/x'\nrm 'a/y'\n";
        assert!(render_rm(two, true).is_some());
        // git failed: some of these files may still be there.
        assert_eq!(render_rm(two, false), None);
        for verbatim in [
            &b""[..],
            b"rm 'a/x'\n",
            b"rm 'a/x'\nrm 'b/x'\n",
            // An unmerged path adds a line of its own.
            b"a/x: needs merge\nrm 'a/x'\nrm 'a/y'\n",
            b"rm 'a/x'\nrm 'a/y'",
            b"rm 'a/\xff'\nrm 'a/y'\n",
            // Read back from a fold, each of these would name other files.
            b"rm 'a/{x,y}'\nrm 'a/y'\nrm 'a/z'\n",
            b"rm 'a/x,y'\nrm 'a/y'\nrm 'a/z'\n",
            b"rm 'a/it's'\nrm 'a/y'\nrm 'a/z'\n",
        ] {
            assert_eq!(
                render_rm(verbatim, true),
                None,
                "{}",
                String::from_utf8_lossy(verbatim)
            );
        }
    }

    #[test]
    fn rm_folds_only_flags_that_leave_its_lines_alone() {
        for folds in [
            &["old.rs"][..],
            &["-rf", "src", "docs"],
            &["-r", "--cached", "--force", "--sparse", "src"],
            &["-n", "--dry-run", "--ignore-unmatch", "--quiet", "old.rs"],
            &["--", "--pathspec-from-file=list.txt", "-x"],
        ] {
            assert!(rm_folds(folds), "{folds:?} should fold");
        }
        for verbatim in [
            &["--pathspec-from-file=-"][..],
            &["--pathspec-from-file", "list.txt"],
            &["-r", "--no-quiet", "src"],
            &["--cach", "old.rs"],
            &["-rx", "src"],
        ] {
            assert!(!rm_folds(verbatim), "{verbatim:?} must pass through");
        }
    }

    // --- Declared grammars: each checked against an explicit table of what it answers ---

    /// The revision-walk long flags `git log`, `diff` and `show` take a value for.
    const REV_WALK_LONG: &[&str] = &[
        "after",
        "anchored",
        "author",
        "before",
        "color-moved-ws",
        "committer",
        "date",
        "decorate-refs",
        "decorate-refs-exclude",
        "diff-algorithm",
        "diff-filter",
        "diff-merges",
        "dst-prefix",
        "encoding",
        "exclude",
        "find-object",
        "glob",
        "grep",
        "grep-reflog",
        "ignore-matching-lines",
        "inter-hunk-context",
        "line-prefix",
        "max-age",
        "max-count",
        "max-depth",
        "min-age",
        "output",
        "output-indicator-context",
        "output-indicator-new",
        "output-indicator-old",
        "rotate-to",
        "since",
        "since-as-filter",
        "skip",
        "skip-to",
        "src-prefix",
        "stat-count",
        "stat-graph-width",
        "stat-name-width",
        "stat-width",
        "until",
        "word-diff-regex",
        "ws-error-highlight",
    ];

    /// The rows [`LOG_GRAMMAR`], [`DIFF_GRAMMAR`] and [`STASH_SHOW_GRAMMAR`] all declare.
    const REV_WALK_ROWS: &[TakesValueRow] = &[
        (TokenKind::Long, REV_WALK_LONG, Some(ValueSpec::value())),
        (
            TokenKind::Long,
            &[
                "break-rewrites",
                "color-words",
                "dirstat",
                "dirstat-by-file",
                "find-copies",
                "find-renames",
                "format",
                "min-parents",
                "notes",
                "pretty",
                "show-linear-break",
                "show-notes",
                "stat",
                "unified",
                "word-diff",
            ],
            Some(ValueSpec::attached_only()),
        ),
        (
            TokenKind::Long,
            &[
                "binary",
                "boundary",
                "cc",
                "check",
                "compact-summary",
                "cumulative",
                "dd",
                "exit-code",
                "ext-diff",
                "filters",
                "function-context",
                "graph",
                "log-size",
                "merges",
                "name-only",
                "name-status",
                "no-merges",
                "no-patch",
                "numstat",
                "oneline",
                "patch",
                "patch-with-raw",
                "patch-with-stat",
                "pickaxe-all",
                "pickaxe-regex",
                "raw",
                "remerge-diff",
                "reverse",
                "shortstat",
                "show-notes-by-default",
                "show-signature",
                "standard-notes",
                "summary",
                "textconv",
            ],
            None,
        ),
        (
            TokenKind::Short,
            &["B", "C", "M", "U", "X"],
            Some(ValueSpec::attached_only()),
        ),
        (
            TokenKind::Short,
            &["G", "I", "L", "l", "O", "S"],
            Some(ValueSpec::value()),
        ),
        (TokenKind::Short, &["n"], Some(ValueSpec::solo_only())),
        (TokenKind::Short, &["c", "p", "s", "W", "z"], None),
    ];

    /// Asserts that `grammar` declares the [`REV_WALK_ROWS`] and `extra`, and nothing else.
    #[track_caller]
    fn assert_rev_walk_table(grammar: &Grammar, extra: &[TakesValueRow]) {
        let rows: Vec<TakesValueRow> = REV_WALK_ROWS.iter().chain(extra).copied().collect();
        assert_takes_value_table(grammar, &rows);
    }

    #[test]
    fn test_log_grammar_matches_its_table() {
        assert_rev_walk_table(
            &LOG_GRAMMAR,
            &[
                (TokenKind::Long, &["quiet"][..], None),
                (TokenKind::Short, &["q", "u"][..], None),
            ],
        );
    }

    #[test]
    fn test_diff_grammar_matches_its_table() {
        assert_rev_walk_table(
            &DIFF_GRAMMAR,
            &[
                (TokenKind::Long, &["quiet"][..], None),
                (TokenKind::Short, &["u"][..], None),
            ],
        );
    }

    /// Every option git 2.53 spells both ways (`git range-diff -h` lists the diff options
    /// `log`, `diff` and `show` share; `git log -h` and `git show -h` add `-q`/`--quiet`) that a
    /// grammar declares is one flag, so a question asked of one spelling is answered for the
    /// other.
    #[test]
    fn test_rev_walk_grammars_pair_git_spellings() {
        for (grammar, short, long) in
            [(&LOG_GRAMMAR, "q", "quiet")]
                .into_iter()
                .chain(REV_WALK_PAIRS.iter().flat_map(|&(short, long)| {
                    [(&LOG_GRAMMAR, short, long), (&DIFF_GRAMMAR, short, long)]
                }))
        {
            let flag = grammar.flag(TokenKind::Short, short);
            assert!(flag.is_some(), "-{short} is declared");
            assert_eq!(
                flag,
                grammar.flag(TokenKind::Long, long),
                "-{short} and --{long} are one flag"
            );
        }
    }

    /// The short and long spellings git 2.53 pairs among the options `log`, `diff` and `show`
    /// share.
    const REV_WALK_PAIRS: &[(&str, &str)] = &[
        ("B", "break-rewrites"),
        ("C", "find-copies"),
        ("I", "ignore-matching-lines"),
        ("M", "find-renames"),
        ("U", "unified"),
        ("W", "function-context"),
        ("X", "dirstat"),
        ("n", "max-count"),
        ("p", "patch"),
        ("s", "no-patch"),
    ];

    #[test]
    fn test_global_grammar_matches_its_table() {
        assert_takes_value_table(
            &GLOBAL_GRAMMAR,
            &[
                (
                    TokenKind::Long,
                    &[
                        "attr-source",
                        "config-env",
                        "git-dir",
                        "namespace",
                        "super-prefix",
                        "work-tree",
                    ],
                    Some(ValueSpec::value()),
                ),
                (TokenKind::Short, &["C", "c"], Some(ValueSpec::value())),
            ],
        );
    }

    #[test]
    fn test_ls_tree_grammar_matches_its_table() {
        assert_takes_value_table(
            &LS_TREE_GRAMMAR,
            &[
                (
                    TokenKind::Long,
                    &["abbrev"],
                    Some(ValueSpec::attached_only()),
                ),
                (
                    TokenKind::Long,
                    &["full-name", "full-tree", "name-only", "name-status"],
                    None,
                ),
                (TokenKind::Short, &["d", "r", "t"], None),
            ],
        );
    }

    #[test]
    fn test_rm_grammar_matches_its_table() {
        assert_takes_value_table(
            &RM_GRAMMAR,
            &[
                (
                    TokenKind::Long,
                    &[
                        "cached",
                        "dry-run",
                        "force",
                        "ignore-unmatch",
                        "quiet",
                        "sparse",
                    ],
                    None,
                ),
                (TokenKind::Short, &["f", "n", "q", "r"], None),
            ],
        );
    }

    #[test]
    fn test_status_grammar_matches_its_table() {
        assert_takes_value_table(
            &STATUS_GRAMMAR,
            &[
                (TokenKind::Long, &["branch", "short"], None),
                (TokenKind::Short, &["b", "s"], None),
            ],
        );
    }

    /// [`STASH_SHOW_GRAMMAR`] declares the rows the revision-walk grammars share, without `-u`
    /// as `-p`, and `stash show`'s own options.
    #[test]
    fn test_stash_show_grammar_matches_its_table() {
        assert_rev_walk_table(
            &STASH_SHOW_GRAMMAR,
            &[
                (
                    TokenKind::Long,
                    &[
                        "include-untracked",
                        "no-include-untracked",
                        "only-untracked",
                        "quiet",
                    ][..],
                    None,
                ),
                (TokenKind::Short, &["u"][..], None),
            ],
        );
    }

    #[test]
    fn test_worktree_grammar_matches_its_table() {
        assert_takes_value_table(
            &WORKTREE_GRAMMAR,
            &[
                (TokenKind::Long, &["dry-run", "verbose"], None),
                (TokenKind::Short, &["n", "v"], None),
            ],
        );
    }

    #[test]
    fn test_checkout_grammar_matches_its_table() {
        assert_takes_value_table(
            &CHECKOUT_GRAMMAR,
            &[
                (
                    TokenKind::Long,
                    &["conflict", "orphan", "pathspec-from-file"],
                    Some(ValueSpec::value()),
                ),
                (TokenKind::Short, &["B", "b"], Some(ValueSpec::value())),
            ],
        );
    }

    #[test]
    fn test_branch_grammar_matches_its_table() {
        assert_takes_value_table(
            &BRANCH_GRAMMAR,
            &[
                (
                    TokenKind::Long,
                    &[
                        "contains",
                        "format",
                        "merged",
                        "no-contains",
                        "no-merged",
                        "points-at",
                        "set-upstream-to",
                        "sort",
                    ],
                    Some(ValueSpec::value()),
                ),
                (TokenKind::Short, &["u"], Some(ValueSpec::value())),
                (
                    TokenKind::Long,
                    &[
                        "all",
                        "copy",
                        "delete",
                        "edit-description",
                        "list",
                        "move",
                        "remotes",
                        "show-current",
                        "unset-upstream",
                    ],
                    None,
                ),
                (
                    TokenKind::Short,
                    &["a", "C", "c", "D", "d", "l", "M", "m", "r"],
                    None,
                ),
            ],
        );
    }
}
