//! tree command - proxy to native tree with token-optimized output
//!
//! This module proxies to the native `tree` command and filters the output
//! to reduce token usage while preserving structure visibility.
//!
//! Token optimization: automatically excludes noise directories via -I pattern
//! unless -a flag is present (respecting user intent).

use super::constants::NOISE_DIRS;
use crate::core::runner::{self, RunOptions};
use crate::core::shell::display_args;
use crate::core::tracking::TimedExecution;
use crate::core::utils::{ChildArgExt, resolve_binary};
use anyhow::Result;
use std::path::Path;

pub fn run(args: &[String], verbose: u8) -> Result<i32> {
    let args = &crate::core::args_utils::restore_double_dash(args);
    let Ok(binary) = resolve_binary("tree") else {
        return run_native(args, verbose);
    };
    if cfg!(windows)
        && binary
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("tree.com"))
    {
        return run_native(args, verbose);
    }
    let mut cmd = std::process::Command::new(binary);

    let show_all = args.iter().any(|a| a == "-a" || a == "--all");
    let has_ignore = args.iter().any(|a| a == "-I" || a.starts_with("--ignore="));

    if !show_all && !has_ignore {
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

/// Options parsed from native `tree` args.
struct TreeOpts {
    show_all: bool,
    dirs_only: bool,
    max_depth: Option<usize>,
    root: String,
}

fn parse_tree_args(args: &[String]) -> Result<TreeOpts> {
    let mut opts = TreeOpts {
        show_all: false,
        dirs_only: false,
        max_depth: None,
        root: ".".into(),
    };
    let mut operands_only = false;
    let mut root_seen = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if !operands_only && arg == "--" {
            operands_only = true;
        } else if !operands_only && arg.starts_with('-') {
            match arg.as_str() {
                "-a" | "--all" => opts.show_all = true,
                "-d" => opts.dirs_only = true,
                level if level.starts_with("-L") => {
                    let value = if level == "-L" {
                        args.next().map(String::as_str)
                    } else {
                        Some(&level[2..])
                    };
                    opts.max_depth = Some(
                        value
                            .and_then(|v| v.parse().ok())
                            .filter(|n| *n > 0)
                            .ok_or_else(|| anyhow::anyhow!("-L requires a positive depth"))?,
                    );
                }
                _ => anyhow::bail!("unsupported native option: {arg}"),
            }
        } else {
            anyhow::ensure!(!root_seen, "native tree supports one directory");
            opts.root.clone_from(arg);
            root_seen = true;
        }
    }
    Ok(opts)
}

/// Native `tree` implementation (cross-platform) used on Windows or when the
/// Unix `tree` binary is unavailable. Prunes [`NOISE_DIRS`] unless `-a`.
fn run_native(args: &[String], verbose: u8) -> Result<i32> {
    let timer = TimedExecution::start();
    let opts = match parse_tree_args(args) {
        Ok(opts) => opts,
        Err(e) => {
            eprintln!("tree: {e}");
            return Ok(2);
        }
    };

    let mut out = String::new();
    out.push_str(&opts.root);
    out.push('\n');

    let mut dirs = 0usize;
    let mut files = 0usize;
    if let Err(e) = render_dir(
        Path::new(&opts.root),
        "",
        &opts,
        1,
        &mut out,
        &mut dirs,
        &mut files,
    ) {
        eprintln!("tree: {}: {e}", opts.root);
        return Ok(2);
    }

    out.push('\n');
    out.push_str(&format!("{dirs} directories, {files} files\n"));

    let filtered = filter_tree_output(&out);

    if verbose > 0 {
        eprintln!("tree (native): {dirs} dirs, {files} files");
    }

    print!("{filtered}");
    timer.track(
        &format!("tree {}", display_args(args)),
        "rtk tree",
        &out,
        &filtered,
    );
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn render_dir(
    dir: &Path,
    prefix: &str,
    opts: &TreeOpts,
    depth: usize,
    out: &mut String,
    dirs: &mut usize,
    files: &mut usize,
) -> std::io::Result<()> {
    if opts.max_depth.is_some_and(|max| depth > max) {
        return Ok(());
    }
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| std::io::Error::other("non-UTF-8 filename"))?;
        let kind = entry.file_type()?;
        let is_dir = kind.is_dir();
        if !opts.show_all
            && (super::ls::is_hidden_entry(&entry, &name)
                || (is_dir && NOISE_DIRS.contains(&name.as_str())))
        {
            continue;
        }
        if opts.dirs_only && !is_dir {
            continue;
        }
        let label = if kind.is_symlink() {
            format!("{name} -> {}", std::fs::read_link(entry.path())?.display())
        } else {
            name
        };
        entries.push((label, is_dir));
    }
    entries.sort();
    let last_idx = entries.len().saturating_sub(1);

    for (idx, (name, is_dir)) in entries.iter().enumerate() {
        let is_last = idx == last_idx;
        let connector = if is_last { "└── " } else { "├── " };
        out.push_str(prefix);
        out.push_str(connector);
        out.push_str(name);
        out.push('\n');

        if *is_dir {
            *dirs += 1;
            let child_prefix = format!("{prefix}{}", if is_last { "    " } else { "│   " });
            render_dir(
                &dir.join(name),
                &child_prefix,
                opts,
                depth + 1,
                out,
                dirs,
                files,
            )?;
        } else {
            *files += 1;
        }
    }
    Ok(())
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
    fn test_parse_tree_args_defaults() {
        let opts = parse_tree_args(&[]).unwrap();
        assert!(!opts.show_all);
        assert!(!opts.dirs_only);
        assert_eq!(opts.max_depth, None);
        assert_eq!(opts.root, ".");
    }

    #[test]
    fn test_parse_tree_args_flags_and_path() {
        let args: Vec<String> = vec!["-a".into(), "-L".into(), "2".into(), "src".into()];
        let opts = parse_tree_args(&args).unwrap();
        assert!(opts.show_all);
        assert_eq!(opts.max_depth, Some(2));
        assert_eq!(opts.root, "src");
    }

    #[test]
    fn test_parse_tree_args_dirs_only_and_inline_depth() {
        let args: Vec<String> = vec!["-d".into(), "-L3".into()];
        let opts = parse_tree_args(&args).unwrap();
        assert!(opts.dirs_only);
        assert_eq!(opts.max_depth, Some(3));
    }

    #[test]
    fn test_parse_tree_args_rejects_ignore_pattern() {
        let args = vec!["-I".into(), "noise".into()];
        assert!(parse_tree_args(&args).is_err());
    }
}
