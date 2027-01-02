//! Recursive directory walker, chunked execution, and skip disclosure for `rtk grep -r/-R`.
//!
//! Walks directory operands via [`ignore::WalkBuilder`] so `.gitignore`, `.ignore`,
//! `.git/info/exclude`, global/parent ignore rules, and `[filters].ignore_dirs` are honored,
//! keeping raw [`OsString`] paths and executing real `grep` in byte-budgeted chunks.

use crate::core::guard::never_worse;
use crate::core::shell::{display_args, with_args};
use crate::core::stream::{CaptureResult, exec_capture_stdin, exec_capture_unguarded};
use crate::core::tracking;
use crate::core::utils::{ChildArgExt, resolved_command, strip_ansi};
use anyhow::{Context, Result};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::{DirEntry, Error as IgnoreError, WalkBuilder};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Active recursive traversal mode for `Engine::Grep`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecursionMode {
    NoFollow,
    FollowSymlinks,
}

/// VCS metadata directories pruned at `depth > 0` without counting as RTK-skipped.
const VCS_DIRS: &[&str] = &[".git", ".svn", ".hg", ".bzr", ".jj", ".sl"];

/// Per-chunk argv byte budget (well below Unix `ARG_MAX` and Windows' 32 KiB cap).
pub(crate) const DEFAULT_CHUNK_BUDGET: usize = if cfg!(windows) { 24 * 1024 } else { 100 * 1024 };

#[derive(Debug, Clone)]
pub(crate) struct WalkOptions {
    pub mode: RecursionMode,
    pub ignore_dirs: Vec<String>,
    pub exclude_dirs: Vec<String>,
    pub git_global: bool,
}

#[derive(Debug, Default)]
pub(crate) struct WalkResult {
    pub operands: Vec<OsString>,
    pub skipped: usize,
    pub errors: Vec<String>,
}

#[derive(Debug)]
pub(crate) enum WalkOutcome {
    NoDirectories,
    Walked(WalkResult),
}

fn is_vcs_dir(name: &OsStr) -> bool {
    name.to_str().is_some_and(|s| VCS_DIRS.contains(&s))
}

/// Compiles directory patterns into a `Gitignore` matcher (`**/<parts>/`) so leading `!`/`#`
/// stay literal, trailing spaces aren't trimmed, and dirs match at any depth.
fn build_dir_matcher(patterns: &[String]) -> Gitignore {
    let mut builder = GitignoreBuilder::new("");
    for raw in patterns {
        let mut parts: Vec<&str> = raw
            .split(|c| c == '/' || (cfg!(windows) && c == '\\'))
            .filter(|seg| !seg.is_empty() && *seg != ".")
            .collect();
        while parts.last() == Some(&"**") {
            parts.pop();
        }
        if !parts.is_empty() {
            let _ = builder.add_line(None, &format!("**/{}/", parts.join("/")));
        }
    }
    builder.build().unwrap_or_else(|_| Gitignore::empty())
}

fn matches_dir(matcher: &Gitignore, path: &Path) -> bool {
    matcher.matched(path, true).is_ignore()
}

/// True if `root` (or an ancestor up to the enclosing VCS root) is ignored by ancestor rules,
/// so explicit targets like `grep -r pat node_modules/pkg` still search inside.
fn is_root_ignored_by_ancestors(root: &Path, git_global: bool) -> bool {
    let Ok(abs_root) = std::fs::canonicalize(root) else {
        return false;
    };
    let mut cur = abs_root.as_path();
    while let Some(parent) = cur.parent() {
        if cur.join(".git").exists() || cur.join(".jj").exists() {
            break;
        }
        let Some(name) = cur.file_name() else {
            break;
        };
        let mut wb = WalkBuilder::new(parent);
        wb.hidden(false)
            .parents(true)
            .ignore(true)
            .git_ignore(true)
            .git_exclude(true)
            .git_global(git_global);
        if let Some(mut m) = wb.build_matchers().into_iter().next() {
            const PROBE: &str = "__rtk_ancestor_probe__";
            if m.matched(name, true).is_ignore()
                || (m.matched(Path::new(name).join(PROBE), false).is_ignore()
                    && !m.matched(PROBE, false).is_ignore())
            {
                return true;
            }
        }
        cur = parent;
    }
    false
}

struct DirFrame {
    depth: usize,
    path: PathBuf,
    expected: usize,
    seen: usize,
}

fn pop_frames_to(stack: &mut Vec<DirFrame>, min_depth: usize, skipped: &mut usize) {
    while stack.last().is_some_and(|top| top.depth >= min_depth) {
        if let Some(f) = stack.pop() {
            *skipped += f.expected.saturating_sub(f.seen);
        }
    }
}

fn count_expected_children(dir: &Path, follow_links: bool, exclude_dirs: &Gitignore) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut count = 0usize;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        let countable_dir = || !is_vcs_dir(&entry.file_name()) && !matches_dir(exclude_dirs, &path);
        if ft.is_dir() {
            count += usize::from(countable_dir());
        } else if ft.is_file() {
            count += 1;
        } else if follow_links && ft.is_symlink() {
            match std::fs::metadata(&path) {
                Ok(md) if md.is_dir() => count += usize::from(countable_dir()),
                Ok(md) if !md.is_file() => {}
                // Regular file or broken symlink (walkdir emits Err at depth+1).
                _ => count += 1,
            }
        }
    }
    count
}

fn unwrap_walk_error(mut err: &IgnoreError) -> (Option<&Path>, &IgnoreError) {
    let mut path = None;
    loop {
        match err {
            IgnoreError::WithPath {
                path: p,
                err: inner,
            } => {
                path = Some(p.as_path());
                err = inner;
            }
            IgnoreError::WithDepth { err: inner, .. }
            | IgnoreError::WithLineNumber { err: inner, .. } => err = inner,
            IgnoreError::Loop { child, .. } => return (Some(child.as_path()), err),
            _ => return (path, err),
        }
    }
}

fn format_walk_error(err: &IgnoreError) -> String {
    let (path, inner) = unwrap_walk_error(err);
    if let IgnoreError::Loop { child, .. } = inner {
        return format!("grep: {}: recursive directory loop\n", child.display());
    }
    let msg = match inner {
        IgnoreError::Io(e) => e.to_string(),
        other => other.to_string(),
    };
    match path {
        Some(p) => format!("grep: {}: {msg}\n", p.display()),
        None => format!("grep: {msg}\n"),
    }
}

/// Strips leading `./` for implicit-CWD parity with GNU `grep -r`, except `./-`
/// which must stay `./-` so `grep -- -` never reads it as stdin.
fn strip_leading_dot_slash(path: PathBuf) -> OsString {
    match path.strip_prefix(".") {
        Ok(s) if !s.as_os_str().is_empty() && s != OsStr::new("-") => s.as_os_str().to_os_string(),
        _ => path.into_os_string(),
    }
}

fn walk_single_root(
    root: &Path,
    strip_dot_slash: bool,
    opts: &WalkOptions,
    matchers: &(Arc<Gitignore>, Arc<Gitignore>),
    out: &mut WalkResult,
) {
    let (ignore_dirs, exclude_dirs) = matchers;
    // User `--exclude-dir` applies at depth 0 for explicit root operands (GNU grep
    // parity), but not to implicit CWD `.`; `.gitignore` and `[filters].ignore_dirs`
    // keep explicit-root override.
    if !strip_dot_slash && matches_dir(exclude_dirs, root) {
        return;
    }

    let follow_links = opts.mode == RecursionMode::FollowSymlinks;
    let root_ignored = is_root_ignored_by_ancestors(root, opts.git_global);

    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .follow_links(follow_links)
        .git_ignore(true)
        .ignore(true)
        .parents(!root_ignored)
        .git_exclude(!root_ignored)
        .git_global(opts.git_global && !root_ignored);

    let (ig, ex) = (Arc::clone(ignore_dirs), Arc::clone(exclude_dirs));
    builder.filter_entry(move |entry: &DirEntry| {
        if entry.depth() == 0 || !entry.file_type().is_some_and(|ft| ft.is_dir()) {
            return true;
        }
        let p = entry.path();
        !is_vcs_dir(entry.file_name()) && !matches_dir(&ex, p) && !matches_dir(&ig, p)
    });

    let mut stack: Vec<DirFrame> = Vec::new();
    for item in builder.build() {
        match item {
            Ok(entry) => {
                let depth = entry.depth();
                pop_frames_to(&mut stack, depth, &mut out.skipped);

                let is_dir = if depth == 0 {
                    std::fs::metadata(entry.path()).is_ok_and(|m| m.is_dir())
                } else {
                    entry.file_type().is_some_and(|ft| ft.is_dir())
                };
                let is_file = entry.file_type().is_some_and(|ft| ft.is_file());

                if depth > 0
                    && (is_dir || is_file)
                    && let Some(parent) = stack.last_mut()
                    && parent.depth + 1 == depth
                {
                    parent.seen += 1;
                }

                if is_dir {
                    stack.push(DirFrame {
                        depth,
                        path: entry.path().to_path_buf(),
                        expected: count_expected_children(entry.path(), follow_links, exclude_dirs),
                        seen: 0,
                    });
                } else if is_file {
                    let p = entry.into_path();
                    out.operands.push(if strip_dot_slash {
                        strip_leading_dot_slash(p)
                    } else {
                        p.into_os_string()
                    });
                }
            }
            Err(err) => {
                let Some(err_depth) = err.depth() else {
                    continue;
                };
                // Unreadable dirs emit `Ok(Dir)` before `Err` at the same depth/path.
                let open_dir = stack.last().is_some_and(|top| {
                    top.depth == err_depth && unwrap_walk_error(&err).0 == Some(top.path.as_path())
                });
                pop_frames_to(&mut stack, err_depth, &mut out.skipped);
                if !open_dir
                    && err_depth > 0
                    && let Some(parent) = stack.last_mut()
                    && parent.depth + 1 == err_depth
                {
                    parent.seen += 1;
                }
                out.errors.push(format_walk_error(&err));
            }
        }
    }
    pop_frames_to(&mut stack, 0, &mut out.skipped);
}

pub(crate) fn walk_grep_operands(paths: &[String], opts: &WalkOptions) -> WalkOutcome {
    let matchers = (
        Arc::new(build_dir_matcher(&opts.ignore_dirs)),
        Arc::new(build_dir_matcher(&opts.exclude_dirs)),
    );
    let mut out = WalkResult::default();
    if paths.is_empty() {
        walk_single_root(Path::new("."), true, opts, &matchers, &mut out);
        return WalkOutcome::Walked(out);
    }
    if !paths.iter().any(|p| p != "-" && Path::new(p).is_dir()) {
        return WalkOutcome::NoDirectories;
    }
    for p in paths {
        if p == "-" || !Path::new(p).is_dir() {
            out.operands.push(OsString::from(p));
        } else {
            walk_single_root(Path::new(p), false, opts, &matchers, &mut out);
        }
    }
    WalkOutcome::Walked(out)
}

fn arg_byte_cost(os: &OsStr) -> usize {
    let overhead = if cfg!(windows) {
        4
    } else {
        1 + std::mem::size_of::<usize>()
    };
    os.as_encoded_bytes().len() + overhead
}

pub(crate) fn chunk_operands(operands: &[OsString], max_bytes: usize) -> Vec<&[OsString]> {
    if operands.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let (mut start, mut used) = (0usize, 0usize);
    for (i, op) in operands.iter().enumerate() {
        let cost = arg_byte_cost(op.as_os_str());
        if i > start && used.saturating_add(cost) > max_bytes {
            chunks.push(&operands[start..i]);
            start = i;
            used = cost;
        } else {
            used = used.saturating_add(cost);
        }
    }
    chunks.push(&operands[start..]);
    chunks
}

pub(crate) fn merge_exit_code(acc: i32, next: i32) -> i32 {
    match (acc, next) {
        (c, _) if c != 0 && c != 1 => c,
        (_, c) if c != 0 && c != 1 => c,
        (0, _) | (_, 0) => 0,
        _ => 1,
    }
}

pub(crate) fn format_skipped_disclosure(skipped: usize, args: &[String]) -> String {
    let unit = if skipped == 1 { "entry" } else { "entries" };
    let bypass = with_args("rtk bypass grep", &display_args(args));
    format!("[rtk] skipped {skipped} ignored {unit}; run `{bypass}` to search all\n")
}

pub(crate) fn emit_walk_errors(errors: &[String], no_messages: bool) {
    if !no_messages {
        for err in errors {
            eprint!("{err}");
        }
    }
}

pub(crate) fn emit_disclosure(
    skipped: usize,
    args: &[String],
    quiet: bool,
    null_sep: bool,
    needs_leading_newline: bool,
) {
    if skipped == 0 || quiet {
        return;
    }
    let note = format_skipped_disclosure(skipped, args);
    if null_sep {
        eprint!("{note}");
    } else {
        if needs_leading_newline {
            println!();
        }
        print!("{note}");
    }
}

fn append_chunk_stdout(combined: &mut String, chunk_stdout: &str, group_sep: Option<&str>) {
    if chunk_stdout.is_empty() {
        return;
    }
    if !combined.is_empty() {
        if !combined.ends_with('\n') && !combined.ends_with('\0') {
            combined.push('\n');
        }
        if let Some(sep) = group_sep {
            combined.push_str(sep);
            combined.push('\n');
        }
    }
    combined.push_str(chunk_stdout);
}

/// True for invocation-level exit-2 failures (bad regex, unknown flag, missing `-f` file)
/// as opposed to per-file I/O errors (`grep: <operand>: ...`).
fn is_invocation_error(res: &CaptureResult, chunk: &[OsString]) -> bool {
    res.exit_code == 2
        && res.stdout.is_empty()
        && !res.stderr.trim().is_empty()
        && !chunk
            .iter()
            .any(|op| res.stderr.contains(&format!(": {}:", op.to_string_lossy())))
}

pub(crate) struct WalkedExecConfig<'a> {
    pub extra_args: &'a [String],
    pub patterns: &'a [String],
    pub raw_args: &'a [String],
    pub real_cmd: &'a str,
    pub show_file: Option<bool>,
    pub wants_show_file: bool,
    pub quiet: bool,
    pub null_sep: bool,
    pub no_messages: bool,
    pub context_group_sep: Option<&'a str>,
    pub pattern_file_stdin: bool,
    pub fold_file_list: bool,
    pub chunk_budget: usize,
}

fn spawn_grep_chunk(
    prefix: &[&str],
    suffix: &[&str],
    cfg: &WalkedExecConfig<'_>,
    chunk: &[OsString],
) -> Result<CaptureResult> {
    let mut cmd = resolved_command("grep");
    cmd.child_args(prefix);
    cmd.child_args(cfg.extra_args);
    cmd.child_args(suffix);
    for p in cfg.patterns {
        cmd.child_args(["-e", p]);
    }
    cmd.child_arg("--");
    cmd.child_args(chunk);

    if cfg.pattern_file_stdin || chunk.iter().any(|op| op.as_os_str() == OsStr::new("-")) {
        exec_capture_stdin(&mut cmd).context("search failed")
    } else {
        exec_capture_unguarded(&mut cmd).context("search failed")
    }
}

enum ChunkRun {
    Completed(CaptureResult, bool),
    UnsupportedParseFlags,
    QuietMatch,
}

fn run_chunks(
    chunks: &[&[OsString]],
    prefix: &[&str],
    suffix: &[&str],
    cfg: &WalkedExecConfig<'_>,
    unsupported_check: Option<fn(&str) -> bool>,
) -> Result<ChunkRun> {
    let (mut stdout, mut stderr) = (String::new(), String::new());
    let (mut exit_code, mut invocation_error) = (1i32, false);

    for (idx, chunk) in chunks.iter().enumerate() {
        let res = spawn_grep_chunk(prefix, suffix, cfg, chunk)?;
        if idx == 0
            && res.exit_code == 2
            && res.stdout.trim().is_empty()
            && unsupported_check.is_some_and(|f| f(&res.stderr))
        {
            return Ok(ChunkRun::UnsupportedParseFlags);
        }
        if unsupported_check.is_none() && cfg.quiet && res.exit_code == 0 {
            return Ok(ChunkRun::QuietMatch);
        }
        append_chunk_stdout(&mut stdout, &res.stdout, cfg.context_group_sep);
        stderr.push_str(&res.stderr);
        exit_code = merge_exit_code(exit_code, res.exit_code);
        if is_invocation_error(&res, chunk) {
            invocation_error = true;
            break;
        }
    }

    Ok(ChunkRun::Completed(
        CaptureResult {
            stdout,
            stderr,
            exit_code,
        },
        invocation_error,
    ))
}

pub(crate) enum WalkedFilteredCapture {
    Captured(CaptureResult, bool),
    UnsupportedParseFlags,
    NeedsSingleProcessStdin,
}

pub(crate) fn capture_walked_filtered(
    parse_flags: &[&str],
    walked: &WalkResult,
    cfg: &WalkedExecConfig<'_>,
    is_unsupported: fn(&str) -> bool,
) -> Result<WalkedFilteredCapture> {
    let chunks = chunk_operands(&walked.operands, cfg.chunk_budget);
    if cfg.pattern_file_stdin && chunks.len() > 1 {
        return Ok(WalkedFilteredCapture::NeedsSingleProcessStdin);
    }
    Ok(
        match run_chunks(&chunks, parse_flags, &[], cfg, Some(is_unsupported))? {
            ChunkRun::UnsupportedParseFlags => WalkedFilteredCapture::UnsupportedParseFlags,
            ChunkRun::Completed(res, inv_err) => WalkedFilteredCapture::Captured(res, inv_err),
            ChunkRun::QuietMatch => WalkedFilteredCapture::Captured(
                CaptureResult {
                    stdout: String::new(),
                    stderr: String::new(),
                    exit_code: 0,
                },
                false,
            ),
        },
    )
}

/// Runs `grep` without RTK parse aids over walked operands in chunks.
/// Returns `Ok(None)` only when `-f -` spans multiple chunks.
pub(crate) fn run_walked_passthrough(
    timer: &tracking::TimedExecution,
    walked: &WalkResult,
    cfg: &WalkedExecConfig<'_>,
    fold_fn: fn(&str) -> Option<String>,
) -> Result<Option<i32>> {
    if walked.operands.is_empty() {
        let exit_code = if walked.errors.is_empty() { 1 } else { 2 };
        emit_walk_errors(&walked.errors, cfg.no_messages);
        emit_disclosure(walked.skipped, cfg.raw_args, cfg.quiet, cfg.null_sep, false);
        timer.track_passthrough(cfg.real_cmd, &tracking::passthrough_label(cfg.real_cmd));
        return Ok(Some(exit_code));
    }

    let chunks = chunk_operands(&walked.operands, cfg.chunk_budget);
    if cfg.pattern_file_stdin && chunks.len() > 1 {
        return Ok(None);
    }

    // Inject `-H` so a 1-file chunk keeps `FILE:`, or restore `-h` stripped by `extract_pattern_path`.
    let prefix: &[&str] = if cfg.show_file != Some(false) && cfg.wants_show_file {
        &["-H"]
    } else {
        &[]
    };
    let suffix: &[&str] = if cfg.show_file == Some(false) {
        &["-h"]
    } else {
        &[]
    };

    let (mut result, invocation_error) = match run_chunks(&chunks, prefix, suffix, cfg, None)? {
        ChunkRun::QuietMatch => {
            timer.track_passthrough(cfg.real_cmd, &tracking::passthrough_label(cfg.real_cmd));
            return Ok(Some(0));
        }
        ChunkRun::UnsupportedParseFlags => return Ok(None),
        ChunkRun::Completed(res, inv_err) => (res, inv_err),
    };

    if !walked.errors.is_empty() {
        result.exit_code = merge_exit_code(result.exit_code, 2);
    }
    emit_walk_errors(&walked.errors, cfg.no_messages);
    if !result.stderr.is_empty() {
        eprint!("{}", result.stderr);
    }

    let cleaned = strip_ansi(&result.stdout);
    let folded = cfg
        .fold_file_list
        .then(|| fold_fn(&cleaned).filter(|f| never_worse(&cleaned, f) == f))
        .flatten();
    let body = folded.as_deref().unwrap_or(&cleaned);
    print!("{body}");
    if !(invocation_error && result.stdout.is_empty()) {
        emit_disclosure(
            walked.skipped,
            cfg.raw_args,
            cfg.quiet,
            cfg.null_sep,
            !body.is_empty() && !body.ends_with('\n'),
        );
    }

    match &folded {
        Some(f) => timer.track(cfg.real_cmd, "rtk grep", &cleaned, f),
        None => timer.track_passthrough(cfg.real_cmd, &tracking::passthrough_label(cfg.real_cmd)),
    }
    Ok(Some(result.exit_code))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn base_opts() -> WalkOptions {
        WalkOptions {
            mode: RecursionMode::NoFollow,
            ignore_dirs: vec![
                ".git".into(),
                "node_modules".into(),
                "target".into(),
                ".claude/worktrees".into(),
            ],
            exclude_dirs: Vec::new(),
            git_global: false,
        }
    }

    fn write_tree(root: &Path, files: &[(&str, &str)]) {
        for (rel, body) in files {
            let p = root.join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(p, body).unwrap();
        }
    }

    fn p_str(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    fn walk_one(path: &Path, opts: &WalkOptions) -> WalkResult {
        match walk_grep_operands(&[p_str(path)], opts) {
            WalkOutcome::Walked(r) => Some(r),
            WalkOutcome::NoDirectories => None,
        }
        .expect("expected WalkOutcome::Walked")
    }

    #[cfg(unix)]
    fn expect_captured(capture: WalkedFilteredCapture) -> (CaptureResult, bool) {
        match capture {
            WalkedFilteredCapture::Captured(res, inv_err) => Some((res, inv_err)),
            _ => None,
        }
        .expect("expected WalkedFilteredCapture::Captured")
    }

    fn operand_strings(res: &WalkResult) -> Vec<String> {
        let mut v: Vec<String> = res
            .operands
            .iter()
            .map(|o| o.to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[cfg(unix)]
    fn test_cfg<'a>(extra_args: &'a [String], patterns: &'a [String]) -> WalkedExecConfig<'a> {
        WalkedExecConfig {
            extra_args,
            patterns,
            raw_args: extra_args,
            real_cmd: "grep -r",
            show_file: None,
            wants_show_file: true,
            quiet: false,
            null_sep: false,
            no_messages: false,
            context_group_sep: None,
            pattern_file_stdin: false,
            fold_file_list: false,
            chunk_budget: 1,
        }
    }

    #[test]
    fn dir_matcher_covers_globs_paths_escapes_and_special_prefixes() {
        let pats: Vec<String> = "build_* a?c v[0-9] b[!a-z]r .claude/worktrees foo/** !bang #cache"
            .split_whitespace()
            .map(str::to_string)
            .collect();
        let m = build_dir_matcher(&pats);
        for hit in "build_123 x/build_ abc v7 b5r .claude/worktrees repo/.claude/worktrees foo a/foo !bang #cache"
            .split_whitespace()
        {
            assert!(matches_dir(&m, Path::new(hit)), "expected match: {hit}");
        }
        for miss in "xbuild_1 ac va bar worktrees .claude/settings".split_whitespace() {
            assert!(
                !matches_dir(&m, Path::new(miss)),
                "unexpected match: {miss}"
            );
        }
        #[cfg(unix)]
        {
            let esc = build_dir_matcher(&[r"a\*b".into()]);
            assert!(matches_dir(&esc, Path::new("a*b")) && !matches_dir(&esc, Path::new("axxxb")));
        }
    }

    #[test]
    fn strip_leading_dot_slash_preserves_dash_file() {
        for (inp, exp) in [
            ("./-", "./-"),
            ("./foo", "foo"),
            ("./-foo.txt", "-foo.txt"),
            ("./--help", "--help"),
        ] {
            assert_eq!(strip_leading_dot_slash(PathBuf::from(inp)), OsStr::new(exp));
        }
    }

    #[test]
    fn walk_keeps_dotfiles_skips_vcs_and_prunes_claude_worktrees() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(
            dir.path(),
            &[
                (".git/HEAD", "ref\n"),
                (".env", "API_KEY=1\n"),
                (".claude/settings.json", "API_KEY=2\n"),
                (".claude/worktrees/wt1/dup.rs", "API_KEY=3\n"),
            ],
        );
        let res = walk_one(dir.path(), &base_opts());
        let files = operand_strings(&res);
        assert!(
            files.iter().any(|f| Path::new(f).ends_with(".env")),
            "{files:?}"
        );
        assert!(
            files
                .iter()
                .any(|f| Path::new(f).ends_with(Path::new(".claude").join("settings.json"))),
            "{files:?}"
        );
        assert!(
            !files
                .iter()
                .any(|f| f.contains("worktrees") || f.contains("HEAD"))
        );
        assert_eq!(res.skipped, 1, "only .claude/worktrees counts, not .git");
    }

    #[test]
    fn walk_emulates_exclude_dir_at_depth_zero_and_nested_without_counting_skipped() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(
            dir.path(),
            &[
                ("gen_one/a.rs", "hit\n"),
                ("src/b.rs", "hit\n"),
                ("node_modules/m.js", "hit\n"),
            ],
        );
        let mut opts = base_opts();
        opts.exclude_dirs = vec!["gen_*".into()];

        let nested = walk_one(dir.path(), &opts);
        let files = operand_strings(&nested);
        assert_eq!(files.len(), 1);
        assert!(Path::new(&files[0]).ends_with(Path::new("src").join("b.rs")));
        assert_eq!(nested.skipped, 1);

        let excluded_root = walk_one(&dir.path().join("gen_one"), &opts);
        assert!(excluded_root.operands.is_empty() && excluded_root.skipped == 0);

        let ignored_root = walk_one(&dir.path().join("node_modules"), &base_opts());
        assert_eq!(ignored_root.operands.len(), 1);
        assert!(Path::new(&operand_strings(&ignored_root)[0]).ends_with("m.js"));
    }

    #[test]
    fn walk_explicit_ignored_roots_override_ancestors_while_normal_subdirs_inherit() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(
            dir.path(),
            &[
                (".git/info/exclude", "local_only/\n"),
                (
                    ".gitignore",
                    "node_modules/\nbuild/**\na/b/\n*.log\n!keep.log\n*.gen\n",
                ),
                ("node_modules/pkg/index.js", "needle\n"),
                ("build/out/app.js", "needle\n"),
                ("a/b/c/hit.txt", "needle\n"),
                ("local_only/x.rs", "needle\n"),
                ("src/keep.rs", "needle\n"),
                ("src/skip.gen", "needle\n"),
                ("skip.log", "needle\n"),
                ("keep.log", "needle\n"),
            ],
        );
        let top = operand_strings(&walk_one(dir.path(), &base_opts()));
        assert!(top.iter().any(|f| Path::new(f).ends_with("keep.log")));
        assert!(
            !top.iter()
                .any(|f| Path::new(f).ends_with("skip.log") || Path::new(f).ends_with("x.rs"))
        );

        for (sub, want) in [
            ("node_modules/pkg", "index.js"),
            ("build", "app.js"),
            ("a/b/c", "hit.txt"),
            ("local_only", "x.rs"),
        ] {
            let res = walk_one(&dir.path().join(sub), &base_opts());
            assert!(
                operand_strings(&res)
                    .iter()
                    .any(|f| Path::new(f).ends_with(want)),
                "explicit {sub}: {res:?}"
            );
        }
        let src = walk_one(&dir.path().join("src"), &base_opts());
        assert_eq!((src.operands.len(), src.skipped), (1, 1));
        assert!(Path::new(&operand_strings(&src)[0]).ends_with("keep.rs"));
    }

    #[test]
    fn walk_no_directories_chunk_merge_and_disclosure_helpers() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        fs::write(&file, "hi\n").unwrap();
        assert!(matches!(
            walk_grep_operands(
                &[
                    p_str(&file),
                    p_str(&dir.path().join("missing.txt")),
                    "-".into()
                ],
                &base_opts()
            ),
            WalkOutcome::NoDirectories
        ));

        let ops: Vec<OsString> = [
            "a.rs",
            "b.rs",
            "very_long_filename_exceeding_budget.rs",
            "c.rs",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        assert_eq!(chunk_operands(&ops, 1).len(), 4);
        assert_eq!(chunk_operands(&ops, 1024), vec![ops.as_slice()]);

        for (a, b, exp) in [
            (1, 1, 1),
            (1, 0, 0),
            (0, 1, 0),
            (0, 2, 2),
            (2, 0, 2),
            (1, 2, 2),
            (2, 1, 2),
        ] {
            assert_eq!(merge_exit_code(a, b), exp);
        }
        assert_eq!(
            format_skipped_disclosure(1, &["-rn".into(), "foo".into(), ".".into()]),
            "[rtk] skipped 1 ignored entry; run `rtk bypass grep -rn foo .` to search all\n"
        );
        assert_eq!(
            format_skipped_disclosure(3, &["-rn".into(), "a b".into(), "src".into()]),
            "[rtk] skipped 3 ignored entries; run `rtk bypass grep -rn 'a b' src` to search all\n"
        );
    }

    #[test]
    fn stack_counter_tracks_nested_subdirs_accurately() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(
            dir.path(),
            &[(".git/HEAD", "ref\n"), (".gitignore", "skip_*.txt\n")],
        );
        for d in 0..10 {
            write_tree(
                &dir.path().join(format!("d{d:02}")),
                &[
                    ("keep.txt", "ok\n"),
                    (&format!("skip_{d}.txt"), "ignored\n"),
                ],
            );
        }
        let res = walk_one(dir.path(), &base_opts());
        assert_eq!((res.operands.len(), res.skipped), (11, 10));
        assert!(res.errors.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn walk_skips_fifos_without_hanging_or_inflating_skipped() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("real.txt"), "needle\n").unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(dir.path().join("pipe.fifo"))
                .status()
                .unwrap()
                .success()
        );
        let res = walk_one(dir.path(), &base_opts());
        assert_eq!((res.operands.len(), res.skipped), (1, 0));
        assert!(res.errors.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn multi_chunk_capture_and_passthrough_handle_context_quiet_stdin_and_fatal_errors() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(
            dir.path(),
            &[
                ("a.txt", "pre1\nHIT\npost1\n"),
                ("b.txt", "pre2\nHIT\npost2\n"),
            ],
        );
        let walked = walk_one(dir.path(), &base_opts());

        // Filtered `-C 1` across 2 chunks inserts `--`.
        let (extra_c, pats) = (
            vec!["-r".into(), "-C".into(), "1".into()],
            vec!["HIT".into()],
        );
        let mut cfg_c = test_cfg(&extra_c, &pats);
        cfg_c.context_group_sep = Some("--");
        let (res, inv) = expect_captured(
            capture_walked_filtered(&["-n", "-H", "-I", "--null"], &walked, &cfg_c, |_| false)
                .unwrap(),
        );
        assert_eq!((res.exit_code, inv), (0, false));
        assert!(
            res.stdout.contains("\n--\n")
                && res.stdout.contains("pre1")
                && res.stdout.contains("pre2")
        );

        // `-f -` across >1 chunk declines on both filtered and passthrough.
        let extra_f = vec!["-r".into(), "-f".into(), "-".into()];
        let mut cfg_f = test_cfg(&extra_f, &[]);
        cfg_f.pattern_file_stdin = true;
        assert!(matches!(
            capture_walked_filtered(&["-n", "-H", "-I", "--null"], &walked, &cfg_f, |_| false)
                .unwrap(),
            WalkedFilteredCapture::NeedsSingleProcessStdin
        ));
        let timer = tracking::TimedExecution::start();
        assert_eq!(
            run_walked_passthrough(&timer, &walked, &cfg_f, |_| None).unwrap(),
            None
        );

        // `-rq` short-circuits on chunk 1 with exit 0.
        let extra_q = vec!["-rq".into()];
        let mut cfg_q = test_cfg(&extra_q, &pats);
        cfg_q.quiet = true;
        assert_eq!(
            run_walked_passthrough(&timer, &walked, &cfg_q, |_| None).unwrap(),
            Some(0)
        );

        // Invalid regex `[` short-circuits after chunk 1: single error line, invocation_error=true.
        let (extra_r, bad_pat) = (vec!["-r".into()], vec!["[".into()]);
        let (bad_res, bad_inv) = expect_captured(
            capture_walked_filtered(
                &["-n", "-H", "-I", "--null"],
                &walked,
                &test_cfg(&extra_r, &bad_pat),
                |_| false,
            )
            .unwrap(),
        );
        assert_eq!(
            (bad_res.exit_code, bad_inv, bad_res.stdout.is_empty()),
            (2, true, true)
        );
        assert_eq!(
            bad_res.stderr.trim().lines().count(),
            1,
            "stderr={}",
            bad_res.stderr
        );
        let extra_l = vec!["-rl".into()];
        assert_eq!(
            run_walked_passthrough(&timer, &walked, &test_cfg(&extra_l, &bad_pat), |_| None)
                .unwrap(),
            Some(2)
        );
    }
}
