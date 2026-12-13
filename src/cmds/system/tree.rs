//! tree command - proxy to native tree with token-optimized output
//!
//! This module proxies to the native `tree` command when a Unix/GNU-compatible
//! `tree` binary is available, and falls back to a built-in Rust directory
//! walker when only Windows `tree.com` is present or when `tree` is not
//! installed.
//!
//! Token optimization: automatically excludes noise directories (`NOISE_DIRS`)
//! unless `-a`/`--all` or `-I`/`--ignore` is present (respecting user intent).

use super::constants::NOISE_DIRS;
use super::find_cmd::glob_match;
use crate::core::runner::{self, RunOptions};
use crate::core::shell::display_args;
use crate::core::tracking;
use crate::core::utils::{ChildArgExt, resolve_binary};
use anyhow::{Result, bail};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::fs::{self, ReadDir};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, PartialEq, Eq)]
enum TreeBackend {
    External(PathBuf),
    Builtin,
}

fn is_windows_tree_com(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("com"))
}

fn select_backend_from(resolved: Option<PathBuf>) -> TreeBackend {
    match resolved {
        Some(path) if !is_windows_tree_com(&path) => TreeBackend::External(path),
        _ => TreeBackend::Builtin,
    }
}

fn select_backend() -> TreeBackend {
    select_backend_from(resolve_binary("tree").ok())
}

pub fn run(args: &[String], verbose: u8) -> Result<i32> {
    run_with_backend(select_backend(), args, verbose)
}

fn run_with_backend(backend: TreeBackend, args: &[String], verbose: u8) -> Result<i32> {
    match backend {
        TreeBackend::External(binary) => run_external(&binary, args, verbose),
        TreeBackend::Builtin => run_builtin(args, verbose),
    }
}

fn run_external(binary: &Path, args: &[String], verbose: u8) -> Result<i32> {
    let mut cmd = Command::new(binary);

    if should_inject_default_ignore(args) {
        let ignore_pattern = NOISE_DIRS.join("|");
        cmd.arg("-I").arg(&ignore_pattern);
    }

    cmd.child_args(args);

    runner::run_filtered(
        cmd,
        "tree",
        &display_args(args),
        |raw| {
            let filtered = filter_tree_output(raw);
            if verbose > 0 {
                eprintln!(
                    "Lines: {} → {} ({}% reduction)",
                    raw.lines().count(),
                    filtered.lines().count(),
                    if raw.lines().count() > 0 {
                        100 - (filtered.lines().count() * 100 / raw.lines().count())
                    } else {
                        0
                    }
                );
            }
            filtered
        },
        RunOptions::stdout_only()
            .early_exit_on_failure()
            .no_trailing_newline(),
    )
}

fn scan_short_cluster(cluster: &str, show_all: &mut bool, has_ignore: &mut bool) -> bool {
    let mut chars = cluster.chars();
    while let Some(ch) = chars.next() {
        match ch {
            'a' => *show_all = true,
            'I' => {
                *has_ignore = true;
                return chars.as_str().is_empty();
            }
            'L' | 'P' | 'o' | 'H' | 'T' => return chars.as_str().is_empty(),
            _ => {}
        }
    }
    false
}

/// Determine whether `-I <NOISE_DIRS>` should be injected for GNU/Unix `tree`.
///
/// Respects `-a`/`--all` (including clustered short flags like `-da`) and
/// user-supplied `-I`/`--ignore`, while ignoring flag values and positionals
/// after `--`.
fn should_inject_default_ignore(args: &[String]) -> bool {
    let mut show_all = false;
    let mut has_ignore = false;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            break;
        }
        if arg == "--all" {
            show_all = true;
        } else if arg == "--ignore" || arg.starts_with("--ignore=") {
            has_ignore = true;
            if arg == "--ignore" {
                i += 1;
            }
        } else if matches!(
            arg.as_str(),
            "--charset" | "--sort" | "--timefmt" | "--filelimit"
        ) {
            i += 1;
        } else if let Some(cluster) = arg
            .strip_prefix('-')
            .filter(|s| !s.is_empty() && !s.starts_with('-'))
            && scan_short_cluster(cluster, &mut show_all, &mut has_ignore)
        {
            i += 1;
        }
        i += 1;
    }

    !show_all && !has_ignore
}

#[derive(Debug, Default, PartialEq, Eq)]
struct BuiltinTreeOptions {
    paths: Vec<String>,
    max_depth: Option<usize>,
    dirs_only: bool,
    show_all: bool,
    has_ignore: bool,
    full_path: bool,
    classify: bool,
    dirs_first: bool,
    ascii: bool,
    gitignore: bool,
    ignore_patterns: Vec<String>,
    match_patterns: Vec<String>,
    show_help: bool,
    show_version: bool,
}

fn push_split_patterns(target: &mut Vec<String>, raw: &str) {
    for pat in raw.split('|') {
        if !pat.is_empty() {
            target.push(pat.to_string());
        }
    }
}

fn parse_positive_level(raw: &str) -> Result<usize> {
    let level: usize = raw
        .parse()
        .map_err(|_| anyhow::anyhow!("tree: Invalid level '{}'.", raw))?;
    if level == 0 {
        bail!("tree: Invalid level, must be greater than 0.");
    }
    Ok(level)
}

fn take_long_value<'a>(
    arg: &'a str,
    inline: Option<&'a str>,
    args: &'a [String],
    index: &mut usize,
) -> Result<&'a str> {
    if let Some(val) = inline {
        return Ok(val);
    }
    *index += 1;
    args.get(*index)
        .map(String::as_str)
        .ok_or_else(|| anyhow::anyhow!("tree: option '{}' requires an argument", arg))
}

fn parse_builtin_args(args: &[String]) -> Result<BuiltinTreeOptions> {
    parse_builtin_args_for(args, cfg!(windows))
}

fn parse_builtin_args_for(
    args: &[String],
    allow_windows_slashes: bool,
) -> Result<BuiltinTreeOptions> {
    let mut opts = BuiltinTreeOptions::default();
    let mut after_double_dash = false;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];

        if after_double_dash {
            opts.paths.push(arg.clone());
            i += 1;
            continue;
        }

        if arg == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }

        if allow_windows_slashes {
            if arg.eq_ignore_ascii_case("/f") {
                i += 1;
                continue;
            }
            if arg.eq_ignore_ascii_case("/a") {
                opts.ascii = true;
                i += 1;
                continue;
            }
            if arg == "/?" {
                opts.show_help = true;
                i += 1;
                continue;
            }
        }

        if arg.starts_with("--") {
            let (name, inline) = match arg.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (arg.as_str(), None),
            };
            match name {
                "--help" => opts.show_help = true,
                "--version" => opts.show_version = true,
                "--all" => opts.show_all = true,
                "--dirsfirst" => opts.dirs_first = true,
                "--noreport" => {}
                "--gitignore" => opts.gitignore = true,
                "--ascii" => opts.ascii = true,
                "--full-path" => opts.full_path = true,
                "--level" => {
                    let val = take_long_value(name, inline, args, &mut i)?;
                    opts.max_depth = Some(parse_positive_level(val)?);
                }
                "--ignore" => {
                    let val = take_long_value(name, inline, args, &mut i)?;
                    opts.has_ignore = true;
                    push_split_patterns(&mut opts.ignore_patterns, val);
                }
                "--charset" => {
                    let val = take_long_value(name, inline, args, &mut i)?;
                    opts.ascii = val.eq_ignore_ascii_case("ascii");
                }
                _ => bail!("tree: unrecognized option '{}'", arg),
            }
            i += 1;
            continue;
        }

        if arg.starts_with('-') && arg.len() > 1 {
            let rest = &arg[1..];
            for (byte_idx, ch) in rest.char_indices() {
                match ch {
                    'a' => opts.show_all = true,
                    'd' => opts.dirs_only = true,
                    'f' => opts.full_path = true,
                    'F' => opts.classify = true,
                    // -h is --human-readable in GNU tree, never --help.
                    'A' | 'C' | 'N' | 'h' | 'n' | 'q' => {}
                    'L' | 'I' | 'P' => {
                        let tail = &rest[byte_idx + ch.len_utf8()..];
                        let val = if !tail.is_empty() {
                            tail
                        } else {
                            i += 1;
                            args.get(i).map(String::as_str).ok_or_else(|| {
                                anyhow::anyhow!("tree: option requires an argument -- '{}'", ch)
                            })?
                        };
                        match ch {
                            'L' => opts.max_depth = Some(parse_positive_level(val)?),
                            'I' => {
                                opts.has_ignore = true;
                                push_split_patterns(&mut opts.ignore_patterns, val);
                            }
                            'P' => push_split_patterns(&mut opts.match_patterns, val),
                            _ => unreachable!(),
                        }
                        break;
                    }
                    _ => bail!("tree: invalid option -- '{}'", ch),
                }
            }
            i += 1;
            continue;
        }

        opts.paths.push(arg.clone());
        i += 1;
    }

    if opts.paths.is_empty() {
        opts.paths.push(".".to_string());
    }

    Ok(opts)
}

fn builtin_help_text() -> &'static str {
    "usage: rtk tree [options] [directory ...]\n\n\
     Options:\n\
       -a, --all            All files are listed (disables default noise-dir filter)\n\
       -d                   List directories only\n\
       -f                   Print the full path prefix for each file\n\
       -F                   Append '/' for directories\n\
       -L level             Descend only level directories deep\n\
       -I pattern           Do not list files matching pattern (supports * ? and |)\n\
       -P pattern           List only files matching pattern (supports * ? and |)\n\
       --dirsfirst          List directories before files\n\
       --gitignore          Filter by .gitignore files\n\
       --charset=ascii      Use ASCII line characters\n\
       --noreport           Do not print file/directory count summary\n\
       --help               Print this help message\n"
}

struct Connectors {
    branch: &'static str,
    last: &'static str,
    vertical: &'static str,
    blank: &'static str,
}

impl Connectors {
    const fn for_ascii(ascii: bool) -> Self {
        if ascii {
            Self {
                branch: "|-- ",
                last: "`-- ",
                vertical: "|   ",
                blank: "    ",
            }
        } else {
            Self {
                branch: "├── ",
                last: "└── ",
                vertical: "│   ",
                blank: "    ",
            }
        }
    }
}

#[derive(Debug, Default)]
struct BuiltinRenderResult {
    output: String,
    dirs: usize,
    files: usize,
    had_error: bool,
    stderr_messages: Vec<String>,
}

struct WalkEntry {
    name: String,
    path: PathBuf,
    is_dir: bool,
    is_symlink: bool,
}

fn effective_ignore_patterns(opts: &BuiltinTreeOptions) -> Vec<String> {
    if !opts.show_all && !opts.has_ignore {
        NOISE_DIRS.iter().map(|s| (*s).to_string()).collect()
    } else {
        opts.ignore_patterns.clone()
    }
}

fn load_dir_gitignore(dir: &Path) -> Option<Gitignore> {
    let path = dir.join(".gitignore");
    if !path.is_file() {
        return None;
    }
    let mut builder = GitignoreBuilder::new(dir);
    builder.add(&path);
    builder.build().ok()
}

fn is_gitignored(stack: &[Gitignore], path: &Path, is_dir: bool) -> bool {
    for gi in stack.iter().rev() {
        let matched = gi.matched(path, is_dir);
        if matched.is_whitelist() {
            return false;
        }
        if matched.is_ignore() {
            return true;
        }
    }
    false
}

fn collect_entries(
    read_dir: ReadDir,
    opts: &BuiltinTreeOptions,
    ignore_patterns: &[String],
    gitignore_stack: &[Gitignore],
) -> Vec<WalkEntry> {
    let mut entries = Vec::new();

    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !opts.show_all && name.starts_with('.') {
            continue;
        }
        if ignore_patterns.iter().any(|p| glob_match(p, &name)) {
            continue;
        }

        let ft = entry.file_type().ok();
        let is_symlink = ft.as_ref().is_some_and(|t| t.is_symlink());
        let is_dir = !is_symlink && ft.as_ref().is_some_and(|t| t.is_dir());
        let path = entry.path();

        if opts.gitignore && is_gitignored(gitignore_stack, &path, is_dir) {
            continue;
        }
        if opts.dirs_only && !is_dir {
            continue;
        }
        if !opts.match_patterns.is_empty()
            && (!is_dir || opts.dirs_only)
            && !opts.match_patterns.iter().any(|p| glob_match(p, &name))
        {
            continue;
        }

        entries.push(WalkEntry {
            name,
            path,
            is_dir,
            is_symlink,
        });
    }

    entries.sort_by(|a, b| {
        if opts.dirs_first {
            (!a.is_dir)
                .cmp(&(!b.is_dir))
                .then_with(|| a.name.cmp(&b.name))
        } else {
            a.name.cmp(&b.name)
        }
    });

    entries
}

struct WalkContext<'a> {
    opts: &'a BuiltinTreeOptions,
    ignore_patterns: &'a [String],
    gitignore_stack: Vec<Gitignore>,
    conn: Connectors,
    result: BuiltinRenderResult,
}

fn format_entry_display(
    item: &WalkEntry,
    display_dir: &str,
    opts: &BuiltinTreeOptions,
) -> (String, String) {
    let full_display = if opts.full_path {
        Path::new(display_dir)
            .join(&item.name)
            .to_string_lossy()
            .into_owned()
    } else {
        item.name.clone()
    };

    let mut line_name = full_display.clone();
    if item.is_dir && opts.classify {
        line_name.push('/');
    }
    if item.is_symlink
        && let Ok(target) = fs::read_link(&item.path)
    {
        line_name.push_str(&format!(" -> {}", target.display()));
    }
    (full_display, line_name)
}

fn walk_dir(
    ctx: &mut WalkContext<'_>,
    dir: &Path,
    display_dir: &str,
    read_dir: ReadDir,
    prefix: &str,
    depth: usize,
) {
    let pushed_gi = ctx
        .opts
        .gitignore
        .then(|| load_dir_gitignore(dir))
        .flatten()
        .map(|gi| ctx.gitignore_stack.push(gi))
        .is_some();

    let entries = collect_entries(
        read_dir,
        ctx.opts,
        ctx.ignore_patterns,
        &ctx.gitignore_stack,
    );
    let total = entries.len();

    for (idx, item) in entries.into_iter().enumerate() {
        let is_last = idx + 1 == total;
        let connector = if is_last {
            ctx.conn.last
        } else {
            ctx.conn.branch
        };
        let (full_display, line_name) = format_entry_display(&item, display_dir, ctx.opts);

        if !item.is_dir {
            ctx.result.files += 1;
            ctx.result
                .output
                .push_str(&format!("{prefix}{connector}{line_name}\n"));
            continue;
        }

        ctx.result.dirs += 1;
        let should_descend = ctx.opts.max_depth.is_none_or(|max| depth < max);
        if !should_descend {
            ctx.result
                .output
                .push_str(&format!("{prefix}{connector}{line_name}\n"));
            continue;
        }

        match fs::read_dir(&item.path) {
            Ok(child_rd) => {
                ctx.result
                    .output
                    .push_str(&format!("{prefix}{connector}{line_name}\n"));
                let next_prefix = format!(
                    "{prefix}{}",
                    if is_last {
                        ctx.conn.blank
                    } else {
                        ctx.conn.vertical
                    }
                );
                walk_dir(
                    ctx,
                    &item.path,
                    &full_display,
                    child_rd,
                    &next_prefix,
                    depth + 1,
                );
            }
            Err(_) => {
                ctx.result.output.push_str(&format!(
                    "{prefix}{connector}{line_name}  [error opening dir]\n"
                ));
            }
        }
    }

    if pushed_gi {
        ctx.gitignore_stack.pop();
    }
}

fn render_builtin_tree(opts: &BuiltinTreeOptions) -> BuiltinRenderResult {
    let ignore_patterns = effective_ignore_patterns(opts);
    let mut ctx = WalkContext {
        opts,
        ignore_patterns: &ignore_patterns,
        gitignore_stack: Vec::new(),
        conn: Connectors::for_ascii(opts.ascii),
        result: BuiltinRenderResult::default(),
    };

    for root in &opts.paths {
        let root_path = Path::new(root);
        if !root_path.exists() {
            ctx.result.had_error = true;
            ctx.result
                .stderr_messages
                .push(format!("tree: '{}': No such file or directory", root));
            continue;
        }
        if !root_path.is_dir() {
            ctx.result
                .output
                .push_str(&format!("{}  [error opening dir]\n", root));
            continue;
        }
        match fs::read_dir(root_path) {
            Ok(rd) => {
                ctx.result.output.push_str(&format!("{}\n", root));
                walk_dir(&mut ctx, root_path, root, rd, "", 1);
            }
            Err(_) => {
                ctx.result.had_error = true;
                ctx.result
                    .output
                    .push_str(&format!("{}  [error opening dir]\n", root));
            }
        }
    }

    ctx.result
}

fn run_builtin(args: &[String], verbose: u8) -> Result<i32> {
    let opts = match parse_builtin_args(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{}", e);
            return Ok(1);
        }
    };

    if opts.show_help {
        print!("{}", builtin_help_text());
        return Ok(0);
    }
    if opts.show_version {
        println!("rtk tree (built-in)");
        return Ok(0);
    }

    let timer = tracking::TimedExecution::start();
    let rendered = render_builtin_tree(&opts);

    for msg in &rendered.stderr_messages {
        eprintln!("{}", msg);
    }

    if rendered.output.is_empty() && rendered.had_error {
        return Ok(1);
    }

    let dir_word = if rendered.dirs == 1 {
        "directory"
    } else {
        "directories"
    };
    let file_word = if rendered.files == 1 { "file" } else { "files" };
    let raw_baseline = format!(
        "{}\n{} {}, {} {}\n",
        rendered.output, rendered.dirs, dir_word, rendered.files, file_word
    );

    let filtered_trimmed = rendered.output.trim_end_matches('\n');
    let shown = runner::emit_guarded(filtered_trimmed, None, &raw_baseline);

    if verbose > 0 {
        eprintln!(
            "tree: built-in walker ({} {}, {} {})",
            rendered.dirs, dir_word, rendered.files, file_word
        );
    }

    let cmd_label = crate::core::shell::with_args("tree", &display_args(args));
    timer.track(
        &cmd_label,
        &format!("rtk {}", cmd_label),
        &raw_baseline,
        &shown,
    );

    Ok(if rendered.had_error { 1 } else { 0 })
}

fn filter_tree_output(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();

    if lines.is_empty() {
        return "\n".to_string();
    }

    let mut filtered_lines = Vec::new();

    for line in lines {
        // Skip the final summary line (e.g., "5 directories, 23 files")
        if line.contains("director") && line.contains("file") {
            continue;
        }

        // Skip empty lines at the end
        if line.trim().is_empty() && filtered_lines.is_empty() {
            continue;
        }

        filtered_lines.push(line);
    }

    // Remove trailing empty lines
    while filtered_lines.last().is_some_and(|l| l.trim().is_empty()) {
        filtered_lines.pop();
    }

    filtered_lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::test_isolation;
    use crate::core::user_env;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_filter_removes_summary() {
        let input = ".\n├── src\n│   └── main.rs\n└── Cargo.toml\n\n2 directories, 3 files\n";
        let output = filter_tree_output(input);
        assert!(!output.contains("directories"));
        assert!(!output.contains("files"));
        assert!(output.contains("main.rs"));
        assert!(output.contains("Cargo.toml"));
    }

    #[test]
    fn test_filter_preserves_structure() {
        let input = ".\n├── src\n│   ├── main.rs\n│   └── lib.rs\n└── tests\n    └── test.rs\n";
        let output = filter_tree_output(input);
        assert!(output.contains("├──"));
        assert!(output.contains("│"));
        assert!(output.contains("└──"));
        assert!(output.contains("main.rs"));
        assert!(output.contains("test.rs"));
    }

    #[test]
    fn test_filter_handles_empty() {
        let input = "";
        let output = filter_tree_output(input);
        assert_eq!(output, "\n");
    }

    #[test]
    fn test_filter_removes_trailing_empty_lines() {
        let input = ".\n├── file.txt\n\n\n";
        let output = filter_tree_output(input);
        assert_eq!(output.matches('\n').count(), 2); // Root + file.txt + final newline
    }

    #[test]
    fn test_filter_summary_variations() {
        // Test different summary formats
        let inputs = vec![
            (".\n└── file.txt\n\n0 directories, 1 file\n", "1 file"),
            (".\n└── file.txt\n\n1 directory, 0 files\n", "1 directory"),
            (".\n└── file.txt\n\n10 directories, 25 files\n", "25 files"),
        ];

        for (input, summary_fragment) in inputs {
            let output = filter_tree_output(input);
            assert!(
                !output.contains(summary_fragment),
                "Should remove summary '{}' from output",
                summary_fragment
            );
            assert!(
                output.contains("file.txt"),
                "Should preserve file.txt in output"
            );
        }
    }

    #[test]
    fn test_noise_dirs_constant() {
        // Verify NOISE_DIRS contains expected patterns
        assert!(NOISE_DIRS.contains(&"node_modules"));
        assert!(NOISE_DIRS.contains(&".git"));
        assert!(NOISE_DIRS.contains(&"target"));
        assert!(NOISE_DIRS.contains(&"__pycache__"));
        assert!(NOISE_DIRS.contains(&".next"));
        assert!(NOISE_DIRS.contains(&"dist"));
        assert!(NOISE_DIRS.contains(&"build"));
    }

    #[test]
    fn backend_selection_routes_windows_tree_com_and_missing_to_builtin() {
        assert_eq!(
            select_backend_from(Some(PathBuf::from(r"C:\Windows\System32\tree.com"))),
            TreeBackend::Builtin
        );
        assert_eq!(
            select_backend_from(Some(PathBuf::from(r"C:\Windows\System32\TREE.COM"))),
            TreeBackend::Builtin
        );
        assert_eq!(select_backend_from(None), TreeBackend::Builtin);
        assert_eq!(
            select_backend_from(Some(PathBuf::from("/usr/bin/tree"))),
            TreeBackend::External(PathBuf::from("/usr/bin/tree"))
        );
        assert_eq!(
            select_backend_from(Some(PathBuf::from(r"C:\tools\gnu\tree.exe"))),
            TreeBackend::External(PathBuf::from(r"C:\tools\gnu\tree.exe"))
        );
    }

    #[test]
    fn external_ignore_injection_respects_flags_and_double_dash() {
        assert!(should_inject_default_ignore(&args(&[])));
        assert!(should_inject_default_ignore(&args(&["-L", "2", "src"])));
        assert!(should_inject_default_ignore(&args(&["--", "-a"])));
        assert!(should_inject_default_ignore(&args(&["--", "-I"])));

        assert!(!should_inject_default_ignore(&args(&["-a"])));
        assert!(!should_inject_default_ignore(&args(&["--all"])));
        assert!(!should_inject_default_ignore(&args(&["-da", "-L", "2"])));
        assert!(!should_inject_default_ignore(&args(&["-I", "*.log"])));
        assert!(!should_inject_default_ignore(&args(&["-I*.log"])));
        assert!(!should_inject_default_ignore(&args(&["--ignore=dist"])));
        assert!(!should_inject_default_ignore(&args(&["--ignore", "dist"])));
    }

    #[test]
    fn builtin_arg_parser_handles_gnu_and_windows_flags() {
        let parsed = parse_builtin_args_for(&args(&["-daL2", "-I", "foo|*.tmp", "src"]), false)
            .expect("parse flags");
        assert!(parsed.dirs_only);
        assert!(parsed.show_all);
        assert_eq!(parsed.max_depth, Some(2));
        assert!(parsed.has_ignore);
        assert_eq!(parsed.ignore_patterns, vec!["foo", "*.tmp"]);
        assert_eq!(parsed.paths, vec!["src"]);

        // -h is human-readable in GNU tree, never help
        let dash_h = parse_builtin_args_for(&args(&["-h", "src"]), false).expect("parse -h");
        assert!(!dash_h.show_help);
        assert_eq!(dash_h.paths, vec!["src"]);

        // Windows /F /A /? switches when Windows slash mode is enabled
        let win = parse_builtin_args_for(&args(&["/F", "/A", r"C:\Users\devon\plugins"]), true)
            .expect("parse windows flags");
        assert!(win.ascii);
        assert!(!win.show_help);
        assert_eq!(win.paths, vec![r"C:\Users\devon\plugins"]);

        let win_help = parse_builtin_args_for(&args(&["/?"]), true).expect("parse /?");
        assert!(win_help.show_help);

        // On Unix, /tmp/dir is treated as a path
        let unix_path = parse_builtin_args_for(&args(&["/tmp/dir"]), false).expect("unix path");
        assert_eq!(unix_path.paths, vec!["/tmp/dir"]);

        // Invalid depth and unknown flags error cleanly
        assert!(parse_builtin_args_for(&args(&["-L", "0"]), false).is_err());
        assert!(parse_builtin_args_for(&args(&["-L", "abc"]), false).is_err());
        assert!(parse_builtin_args_for(&args(&["--unknown"]), false).is_err());
        assert!(parse_builtin_args_for(&args(&["-Z"]), false).is_err());
    }

    #[test]
    fn builtin_tree_filters_noise_dirs_and_hidden_by_default() {
        let tmp = test_isolation::tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(root.join("target/artifacts")).unwrap();
        fs::create_dir_all(root.join(".git/objects")).unwrap();
        fs::create_dir_all(root.join("demo.egg-info")).unwrap();
        fs::write(root.join("Cargo.toml"), "").unwrap();
        fs::write(root.join("src/main.rs"), "").unwrap();
        fs::write(root.join("node_modules/pkg/index.js"), "").unwrap();
        fs::write(root.join(".hidden"), "").unwrap();
        fs::write(root.join(".DS_Store"), "").unwrap();

        let opts = parse_builtin_args_for(&args(&[&root.to_string_lossy()]), true).unwrap();
        let rendered = render_builtin_tree(&opts);

        assert!(!rendered.had_error);
        assert!(rendered.output.contains("Cargo.toml"));
        assert!(rendered.output.contains("src"));
        assert!(rendered.output.contains("main.rs"));
        assert!(!rendered.output.contains("node_modules"));
        assert!(!rendered.output.contains("target"));
        assert!(!rendered.output.contains(".git"));
        assert!(!rendered.output.contains("demo.egg-info"));
        assert!(!rendered.output.contains(".hidden"));
        assert!(!rendered.output.contains(".DS_Store"));
        assert!(!rendered.output.contains("directories"));
        assert!(!rendered.output.contains("files"));
    }

    #[test]
    fn builtin_tree_respects_all_and_custom_ignore_patterns() {
        let tmp = test_isolation::tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("node_modules")).unwrap();
        fs::create_dir_all(root.join("dist")).unwrap();
        fs::write(root.join(".env"), "KEY=1").unwrap();
        fs::write(root.join("app.log"), "log").unwrap();
        fs::write(root.join("main.rs"), "").unwrap();

        // -a shows hidden files AND NOISE_DIRS
        let all_opts =
            parse_builtin_args_for(&args(&["-a", &root.to_string_lossy()]), true).unwrap();
        let all_rendered = render_builtin_tree(&all_opts);
        assert!(all_rendered.output.contains(".env"));
        assert!(all_rendered.output.contains("node_modules"));
        assert!(all_rendered.output.contains("dist"));

        // -a -I "dist|*.log" keeps .env and node_modules, ignores dist and *.log
        let custom_all = parse_builtin_args_for(
            &args(&["-a", "-I", "dist|*.log", &root.to_string_lossy()]),
            true,
        )
        .unwrap();
        let custom_rendered = render_builtin_tree(&custom_all);
        assert!(custom_rendered.output.contains(".env"));
        assert!(custom_rendered.output.contains("node_modules"));
        assert!(!custom_rendered.output.contains("dist"));
        assert!(!custom_rendered.output.contains("app.log"));

        // -I "*.log" alone does not inject NOISE_DIRS (matches GNU tree proxy)
        let custom_only =
            parse_builtin_args_for(&args(&["-I", "*.log", &root.to_string_lossy()]), true).unwrap();
        let custom_only_rendered = render_builtin_tree(&custom_only);
        assert!(custom_only_rendered.output.contains("node_modules"));
        assert!(!custom_only_rendered.output.contains("app.log"));
        assert!(!custom_only_rendered.output.contains(".env"));
    }

    #[test]
    fn builtin_tree_respects_depth_dirs_only_ascii_full_path_and_dirsfirst() {
        let tmp = test_isolation::tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("a_dir/nested")).unwrap();
        fs::write(root.join("a_dir/nested/deep.txt"), "").unwrap();
        fs::write(root.join("b_file.txt"), "").unwrap();
        let root_s = root.to_string_lossy().into_owned();

        // Depth 1: shows a_dir and b_file.txt, not nested
        let d1 = parse_builtin_args_for(&args(&["-L", "1", &root_s]), true).unwrap();
        let r1 = render_builtin_tree(&d1);
        assert!(r1.output.contains("├── a_dir\n"));
        assert!(r1.output.contains("└── b_file.txt\n"));
        assert!(!r1.output.contains("nested"));

        // Directories only (-d)
        let dirs = parse_builtin_args_for(&args(&["-d", &root_s]), true).unwrap();
        let r_dirs = render_builtin_tree(&dirs);
        assert!(r_dirs.output.contains("a_dir"));
        assert!(r_dirs.output.contains("nested"));
        assert!(!r_dirs.output.contains("b_file.txt"));
        assert!(!r_dirs.output.contains("deep.txt"));

        // ASCII mode via Windows /A and full path via -f and classify via -F
        let ascii_opts = parse_builtin_args_for(&args(&["/A", "-f", "-F", &root_s]), true).unwrap();
        let r_ascii = render_builtin_tree(&ascii_opts);
        assert!(r_ascii.output.contains("|-- "));
        assert!(r_ascii.output.contains("`-- "));
        assert!(r_ascii.output.contains("a_dir/"));
        assert!(
            r_ascii
                .output
                .contains(root.join("a_dir").to_string_lossy().as_ref())
        );

        // --dirsfirst puts z_dir before a_file.txt
        fs::create_dir_all(root.join("z_dir")).unwrap();
        fs::write(root.join("a_file.txt"), "").unwrap();
        let df = parse_builtin_args_for(&args(&["--dirsfirst", "-L", "1", &root_s]), true).unwrap();
        let r_df = render_builtin_tree(&df);
        let z_pos = r_df.output.find("z_dir").unwrap();
        let a_file_pos = r_df.output.find("a_file.txt").unwrap();
        assert!(
            z_pos < a_file_pos,
            "dirsfirst should list z_dir before a_file.txt"
        );
    }

    #[test]
    fn builtin_tree_respects_gitignore_when_requested() {
        let tmp = test_isolation::tempdir();
        let root = tmp.path();
        fs::write(root.join(".gitignore"), "*.secret\nignored_dir/\n").unwrap();
        fs::create_dir_all(root.join("ignored_dir")).unwrap();
        fs::write(root.join("ignored_dir/x.txt"), "").unwrap();
        fs::write(root.join("app.secret"), "").unwrap();
        fs::write(root.join("keep.txt"), "").unwrap();
        let root_s = root.to_string_lossy().into_owned();

        let gi_opts = parse_builtin_args_for(&args(&["--gitignore", &root_s]), true).unwrap();
        let r_gi = render_builtin_tree(&gi_opts);
        assert!(r_gi.output.contains("keep.txt"));
        assert!(!r_gi.output.contains("app.secret"));
        assert!(!r_gi.output.contains("ignored_dir"));
    }

    #[test]
    fn builtin_tree_reports_missing_path() {
        let tmp = test_isolation::tempdir();
        let missing = tmp.path().join("does_not_exist");
        let opts = parse_builtin_args_for(&args(&[&missing.to_string_lossy()]), true).unwrap();
        let rendered = render_builtin_tree(&opts);
        assert!(rendered.had_error);
        assert_eq!(rendered.stderr_messages.len(), 1);
        assert!(rendered.stderr_messages[0].contains("No such file or directory"));
    }

    #[cfg(unix)]
    #[test]
    fn builtin_tree_does_not_loop_on_directory_symlink() {
        let tmp = test_isolation::tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("sub")).unwrap();
        std::os::unix::fs::symlink(root, root.join("sub/loop")).unwrap();
        let opts = parse_builtin_args_for(&args(&[&root.to_string_lossy()]), false).unwrap();
        let rendered = render_builtin_tree(&opts);
        assert!(!rendered.had_error);
        assert!(rendered.output.contains("loop -> "));
    }

    #[test]
    fn builtin_tree_respects_match_pattern_p() {
        let tmp = test_isolation::tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/main.rs"), "").unwrap();
        fs::write(root.join("src/notes.txt"), "").unwrap();
        fs::write(root.join("README.md"), "").unwrap();
        let root_s = root.to_string_lossy().into_owned();

        let opts = parse_builtin_args_for(&args(&["-P", "*.rs", &root_s]), true).unwrap();
        let rendered = render_builtin_tree(&opts);
        assert!(rendered.output.contains("src"));
        assert!(rendered.output.contains("main.rs"));
        assert!(!rendered.output.contains("notes.txt"));
        assert!(!rendered.output.contains("README.md"));
    }

    #[test]
    fn run_uses_builtin_fallback_without_external_tree() {
        let tmp = test_isolation::tempdir();
        let root = tmp.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("node_modules")).unwrap();
        fs::write(root.join("src/lib.rs"), "").unwrap();
        let root_s = root.to_string_lossy().into_owned();

        let tee = test_isolation::tempdir();
        user_env::with_path("RTK_TEE_DIR", Some(tee.path()), || {
            let exit = run_with_backend(TreeBackend::Builtin, &args(&[&root_s]), 0).unwrap();
            assert_eq!(exit, 0);
        });

        #[cfg(windows)]
        {
            // On Windows CI, System32\tree.com is on PATH: verify public `run`
            // routes away from tree.com and succeeds without passing -I to it.
            user_env::with_path("RTK_TEE_DIR", Some(tee.path()), || {
                let exit = run(&args(&[&root_s]), 0).unwrap();
                assert_eq!(exit, 0);
            });
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_preserves_external_gnu_tree_and_injects_ignore() {
        use std::os::unix::fs::PermissionsExt;

        let bin_dir = test_isolation::tempdir();
        let log_file = bin_dir.path().join("args.log");
        let fake_tree = bin_dir.path().join("tree");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nprintf '.\\n└── ok.txt\\n\\n0 directories, 1 file\\n'\n",
            log_file.display()
        );
        fs::write(&fake_tree, script).unwrap();
        let mut perms = fs::metadata(&fake_tree).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_tree, perms).unwrap();

        let tee = test_isolation::tempdir();
        user_env::with_path("RTK_TEE_DIR", Some(tee.path()), || {
            let exit = run_with_backend(
                TreeBackend::External(fake_tree.clone()),
                &args(&["-L", "2"]),
                0,
            )
            .unwrap();
            assert_eq!(exit, 0);
            let logged = fs::read_to_string(&log_file).unwrap();
            let lines: Vec<&str> = logged.lines().collect();
            assert_eq!(lines[0], "-I");
            assert!(lines[1].contains("node_modules"));
            assert_eq!(lines[2], "-L");
            assert_eq!(lines[3], "2");

            // With -a, -I must not be injected
            let exit_all =
                run_with_backend(TreeBackend::External(fake_tree), &args(&["-a"]), 0).unwrap();
            assert_eq!(exit_all, 0);
            let logged_all = fs::read_to_string(&log_file).unwrap();
            assert!(!logged_all.contains("-I"));
            assert!(logged_all.lines().any(|l| l == "-a"));
        });
    }
}
