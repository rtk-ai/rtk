//! Compact filter for `wc` — strips redundant paths and alignment padding.
//!
//! Compression examples:
//! - `wc file.py`     → `30L 96W 978B`
//! - `wc -l file.py`  → `30`
//! - `wc -w file.py`  → `96`
//! - `wc -c file.py`  → `978`
//! - `wc -l *.py`     → table with common path prefix stripped

use crate::core::runner::{self, RunOptions};
use crate::core::shell::display_args;
use crate::core::utils::{ChildArgExt, resolved_command};
use anyhow::Result;

pub fn run(args: &[String], verbose: u8) -> Result<i32> {
    let mut cmd = resolved_command("wc");
    cmd.child_args(args);

    if verbose > 0 {
        eprintln!("Running: wc {}", args.join(" "));
    }

    let mode = detect_mode(args);

    // No file operands → wc reads from stdin. Forward rtk's stdin to the child
    // so `cat file | rtk wc` counts the piped data instead of reporting zero.
    let reads_stdin = !args.iter().any(|a| !a.starts_with('-'));
    let opts = if reads_stdin {
        RunOptions::stdout_only().inherit_stdin()
    } else {
        RunOptions::stdout_only()
    };

    runner::run_filtered(
        cmd,
        "wc",
        &display_args(args),
        |stdout| filter_wc_output(stdout, &mode),
        opts,
    )
}

/// Which columns the user requested
#[derive(Debug, PartialEq)]
enum WcMode {
    /// Default: lines, words, bytes (3 columns)
    Full,
    /// Lines only (-l)
    Lines,
    /// Words only (-w)
    Words,
    /// Bytes only (-c)
    Bytes,
    /// Chars only (-m)
    Chars,
    /// Multiple flags combined — keep compact format
    Mixed,
}

fn detect_mode(args: &[String]) -> WcMode {
    let flags: Vec<&str> = args
        .iter()
        .filter(|a| a.starts_with('-'))
        .map(|s| s.as_str())
        .collect();

    if flags.is_empty() {
        return WcMode::Full;
    }

    // Collect all single-char flags (handles combined flags like -lw)
    let mut has_l = false;
    let mut has_w = false;
    let mut has_c = false;
    let mut has_m = false;
    let mut flag_count = 0;

    for flag in &flags {
        for ch in flag.chars().skip(1) {
            match ch {
                'l' => {
                    has_l = true;
                    flag_count += 1;
                }
                'w' => {
                    has_w = true;
                    flag_count += 1;
                }
                'c' => {
                    has_c = true;
                    flag_count += 1;
                }
                'm' => {
                    has_m = true;
                    flag_count += 1;
                }
                _ => {}
            }
        }
    }

    if flag_count == 0 {
        return WcMode::Full;
    }
    if flag_count > 1 {
        return WcMode::Mixed;
    }

    if has_l {
        WcMode::Lines
    } else if has_w {
        WcMode::Words
    } else if has_c {
        WcMode::Bytes
    } else if has_m {
        WcMode::Chars
    } else {
        WcMode::Full
    }
}

fn filter_wc_output(raw: &str, mode: &WcMode) -> String {
    let lines: Vec<&str> = raw.trim().lines().collect();

    if lines.is_empty() {
        return String::new();
    }

    // Single file (one output line, no "total")
    if lines.len() == 1 {
        return format_single_line(lines[0], mode);
    }

    // Multiple files — compact table
    format_multi_line(&lines, mode)
}

/// Split a wc output line into its leading counts (at most `max_columns`) and the file name.
///
/// The name is everything after the single space wc prints behind the last count, so
/// spaces inside it survive. It is empty when wc read stdin.
fn split_counts(line: &str, max_columns: usize) -> (Vec<&str>, &str) {
    let mut counts = Vec::new();
    let mut rest = line;

    while counts.len() < max_columns {
        let padded = rest.trim_start_matches(' ');
        let (word, after) = padded.split_once(' ').unwrap_or((padded, ""));
        if word.is_empty() || !word.bytes().all(|b| b.is_ascii_digit()) {
            break;
        }
        counts.push(word);
        rest = after;
    }

    (counts, rest)
}

/// Format a single wc output line (one file or stdin)
fn format_single_line(line: &str, mode: &WcMode) -> String {
    let (counts, _) = split_counts(line, usize::MAX);

    match (mode, counts.as_slice()) {
        (WcMode::Full, [l, w, b, ..]) => format!("{l}L {w}W {b}B"),
        (WcMode::Full, _) | (_, []) => line.trim().to_string(),
        (WcMode::Mixed, _) => counts.join(" "),
        // First number is the only requested column
        (_, [count, ..]) => count.to_string(),
    }
}

/// Format multiple files as a compact table
fn format_multi_line(lines: &[&str], mode: &WcMode) -> String {
    // A file name can start with a number too. Every line has the same columns, so the
    // line with the fewest leading numbers (usually the total) tells how many are counts.
    let columns = lines
        .iter()
        .map(|line| split_counts(line, usize::MAX).0.len())
        .min()
        .unwrap_or(0);
    let mut rows: Vec<(Vec<&str>, &str)> = lines
        .iter()
        .map(|line| split_counts(line, columns))
        .collect();

    // wc prints the total last; anywhere else, `total` is a file name
    let total = rows.pop_if(|(_, name)| *name == "total");

    // Find common directory prefix to shorten paths
    let paths: Vec<&str> = rows.iter().map(|(_, name)| *name).collect();
    let common_prefix = find_common_prefix(&paths);

    let mut result: Vec<String> = rows
        .iter()
        .map(|(counts, name)| {
            let name = strip_prefix(name, &common_prefix);
            format!("{} {}", format_counts(counts, mode), name)
        })
        .collect();
    if let Some((counts, _)) = total {
        result.push(format!("Σ {}", format_counts(&counts, mode)));
    }

    result.join("\n")
}

fn format_counts(counts: &[&str], mode: &WcMode) -> String {
    match (mode, counts) {
        (WcMode::Full, [l, w, b]) => format!("{l}L {w}W {b}B"),
        (WcMode::Full | WcMode::Mixed, _) => counts.join(" "),
        (_, _) => counts.first().unwrap_or(&"0").to_string(),
    }
}

/// Find common directory prefix among paths
fn find_common_prefix(paths: &[&str]) -> String {
    if paths.len() <= 1 {
        return String::new();
    }

    let first = paths[0];
    let prefix = if let Some(pos) = first.rfind('/') {
        &first[..=pos]
    } else {
        return String::new();
    };

    if paths.iter().all(|p| p.starts_with(prefix)) {
        return prefix.to_string();
    }

    // Try shorter prefixes by removing right-most segments
    let mut candidate = prefix.to_string();
    while !candidate.is_empty() {
        if paths.iter().all(|p| p.starts_with(&candidate)) {
            return candidate;
        }
        if let Some(pos) = candidate[..candidate.len() - 1].rfind('/') {
            candidate.truncate(pos + 1);
        } else {
            return String::new();
        }
    }
    String::new()
}

/// Strip common prefix from a path
fn strip_prefix<'a>(path: &'a str, prefix: &str) -> &'a str {
    if prefix.is_empty() {
        return path;
    }
    path.strip_prefix(prefix).unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_single_file_full() {
        let raw = "      30      96     978 scripts/find_duplicate_attrs.py\n";
        let result = filter_wc_output(raw, &WcMode::Full);
        assert_eq!(result, "30L 96W 978B");
    }

    #[test]
    fn test_single_file_lines_only() {
        let raw = "      30 scripts/find_duplicate_attrs.py\n";
        let result = filter_wc_output(raw, &WcMode::Lines);
        assert_eq!(result, "30");
    }

    #[test]
    fn test_single_file_words_only() {
        let raw = "      96 scripts/find_duplicate_attrs.py\n";
        let result = filter_wc_output(raw, &WcMode::Words);
        assert_eq!(result, "96");
    }

    #[test]
    fn test_stdin_full() {
        let raw = "      30      96     978\n";
        let result = filter_wc_output(raw, &WcMode::Full);
        assert_eq!(result, "30L 96W 978B");
    }

    #[test]
    fn test_stdin_lines() {
        let raw = "      30\n";
        let result = filter_wc_output(raw, &WcMode::Lines);
        assert_eq!(result, "30");
    }

    #[test]
    fn test_multi_file_lines() {
        let raw = "      30 src/main.rs\n      50 src/lib.rs\n      80 total\n";
        let result = filter_wc_output(raw, &WcMode::Lines);
        assert_eq!(result, "30 main.rs\n50 lib.rs\nΣ 80");
    }

    #[test]
    fn test_multi_file_full() {
        let raw = "      30      96     978 src/main.rs\n      50     120    1500 src/lib.rs\n      80     216    2478 total\n";
        let result = filter_wc_output(raw, &WcMode::Full);
        assert_eq!(
            result,
            "30L 96W 978B main.rs\n50L 120W 1500B lib.rs\nΣ 80L 216W 2478B"
        );
    }

    #[test]
    fn test_multi_file_keeps_spaces_in_names() {
        let lines = "       2 sp ace.txt\n       2 x.txt\n       4 total\n";
        assert_eq!(
            filter_wc_output(lines, &WcMode::Lines),
            "2 sp ace.txt\n2 x.txt\nΣ 4"
        );

        let full = "       2       3       6 sp ace.txt\n       2       3       6 x.txt\n       4       6      12 total\n";
        assert_eq!(
            filter_wc_output(full, &WcMode::Full),
            "2L 3W 6B sp ace.txt\n2L 3W 6B x.txt\nΣ 4L 6W 12B"
        );
    }

    #[test]
    fn test_multi_file_strips_common_prefix_with_spaces() {
        let raw = "       2 my docs/a.txt\n       2 my docs/b c.txt\n       4 total\n";
        let result = filter_wc_output(raw, &WcMode::Lines);
        assert_eq!(result, "2 a.txt\n2 b c.txt\nΣ 4");
    }

    #[test]
    fn test_file_name_ending_in_total_is_not_the_total_line() {
        let raw = "       2 sub total\n       2 total\n       4 total\n";
        let result = filter_wc_output(raw, &WcMode::Lines);
        assert_eq!(result, "2 sub total\n2 total\nΣ 4");
    }

    #[test]
    fn test_multi_file_mixed_strips_prefix_from_numeric_names() {
        let raw =
            "       2       3 logs/2024 12\n       2       3 logs/x.txt\n       4       6 total\n";
        let result = filter_wc_output(raw, &WcMode::Mixed);
        assert_eq!(result, "2 3 2024 12\n2 3 x.txt\nΣ 4 6");
    }

    #[test]
    fn test_single_file_mixed_drops_whole_name_with_spaces() {
        let raw = "       2       3 sp ace.txt\n";
        let result = filter_wc_output(raw, &WcMode::Mixed);
        assert_eq!(result, "2 3");
    }

    #[test]
    fn test_name_words_are_not_read_as_counts() {
        // `wc -L "a b c.txt"` prints one column but has no mode of its own
        let raw = "       3 a b c.txt\n";
        let result = filter_wc_output(raw, &WcMode::Full);
        assert_eq!(result, "3 a b c.txt");
    }

    #[test]
    fn test_detect_mode_full() {
        let args: Vec<String> = vec!["file.py".into()];
        assert_eq!(detect_mode(&args), WcMode::Full);
    }

    #[test]
    fn test_detect_mode_lines() {
        let args: Vec<String> = vec!["-l".into(), "file.py".into()];
        assert_eq!(detect_mode(&args), WcMode::Lines);
    }

    #[test]
    fn test_detect_mode_mixed() {
        let args: Vec<String> = vec!["-lw".into(), "file.py".into()];
        assert_eq!(detect_mode(&args), WcMode::Mixed);
    }

    #[test]
    fn test_detect_mode_separate_flags() {
        let args: Vec<String> = vec!["-l".into(), "-w".into(), "file.py".into()];
        assert_eq!(detect_mode(&args), WcMode::Mixed);
    }

    #[test]
    fn test_common_prefix() {
        let paths = vec!["src/main.rs", "src/lib.rs", "src/utils.rs"];
        assert_eq!(find_common_prefix(&paths), "src/");
    }

    #[test]
    fn test_no_common_prefix() {
        let paths = vec!["main.rs", "lib.rs"];
        assert_eq!(find_common_prefix(&paths), "");
    }

    #[test]
    fn test_deep_common_prefix() {
        let paths = vec!["src/cmd/wc.rs", "src/cmd/ls.rs"];
        assert_eq!(find_common_prefix(&paths), "src/cmd/");
    }

    #[test]
    fn test_empty() {
        let raw = "";
        let result = filter_wc_output(raw, &WcMode::Full);
        assert_eq!(result, "");
    }
}
