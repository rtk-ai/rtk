//! Filters directory listings into a compact tree format.

use super::constants::NOISE_DIRS;
use crate::core::arg_tokenizer::{
    self, Abbreviation, Attachment, Dialect, Flag, Grammar, Token, TokenKind, ValueSpec,
};
use crate::core::args_utils;
use crate::core::guard::never_worse;
use crate::core::runner::{self, RunOptions};
use crate::core::shell::display_args;
use crate::core::tracking::{TimedExecution, estimate_tokens};
use crate::core::truncate::CAP_INVENTORY;
use crate::core::utils::{ChildArgExt, resolved_command, tool_exists};
use anyhow::Result;
use regex::Regex;
use std::process::Stdio;
use std::sync::LazyLock;

/// Matches the date+time portion in `ls -la` output, which serves as a
/// stable anchor regardless of owner/group column width.
/// E.g.: " Mar 31 16:18 " or " Dec 25  2024 "
static LS_DATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\s+(Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)\s+\d{1,2}\s+(?:\d{4}|\d{2}:\d{2})\s+"
    )
    .unwrap()
});

/// A `[=WHEN]` option's value: attached only, since real `ls --color always` lists a file
/// named `always` rather than reading it as the value.
const WHEN: ValueSpec = ValueSpec::attached_only();

/// A mandatory value, which claims a literal `--` as its value, as `ls -I -- -al` does.
const MANDATORY: ValueSpec = ValueSpec::value().claiming_dash_dash();

const ALL: Flag = Flag::long("all");
const ALMOST_ALL: Flag = Flag::long("almost-all");
const FORMAT: Flag = Flag::long("format").takes(MANDATORY);
const FULL_TIME: Flag = Flag::long("full-time");
const HUMAN_READABLE: Flag = Flag::long("human-readable");
/// `-n`'s long spelling: a long listing with numeric owner and group.
const NUMERIC_UID_GID: Flag = Flag::long("numeric-uid-gid");
const SI: Flag = Flag::long("si");

/// Every long option GNU ls accepts, transcribed from its own `--help`. Needed in full, not
/// just the value-taking ones: ls resolves unambiguous abbreviations (`--sor time` sorts by
/// time), and an abbreviation is only unambiguous against the whole set. Both flavours share it:
/// they differ in their short options.
const LONG_FLAGS: &[Flag] = &[
    ALL,
    ALMOST_ALL,
    Flag::long("author"),
    Flag::long("block-size").takes(MANDATORY),
    Flag::long("classify").takes(WHEN),
    Flag::long("color").takes(WHEN),
    Flag::long("context"),
    Flag::long("dereference"),
    Flag::long("dereference-command-line"),
    Flag::long("dereference-command-line-symlink-to-dir"),
    Flag::long("directory"),
    Flag::long("dired"),
    Flag::long("escape"),
    Flag::long("file-type"),
    FORMAT,
    FULL_TIME,
    Flag::long("group-directories-first"),
    Flag::long("help"),
    Flag::long("hide").takes(MANDATORY),
    Flag::long("hide-control-chars"),
    HUMAN_READABLE,
    Flag::long("hyperlink").takes(WHEN),
    Flag::long("ignore").takes(MANDATORY),
    Flag::long("ignore-backups"),
    Flag::long("indicator-style").takes(MANDATORY),
    Flag::long("inode"),
    Flag::long("kibibytes"),
    Flag::long("literal"),
    Flag::long("no-group"),
    NUMERIC_UID_GID,
    Flag::long("quote-name"),
    Flag::long("quoting-style").takes(MANDATORY),
    Flag::long("recursive"),
    Flag::long("reverse"),
    Flag::long("show-control-chars"),
    SI,
    Flag::long("size"),
    Flag::long("sort").takes(MANDATORY),
    Flag::long("tabsize").takes(MANDATORY),
    Flag::long("time").takes(MANDATORY),
    Flag::long("time-style").takes(MANDATORY),
    Flag::long("version"),
    Flag::long("width").takes(MANDATORY),
    Flag::long("zero"),
];

/// Every word GNU ls accepts for `--format=WORD`. ls resolves an unambiguous abbreviation of a
/// *value* the same way it does an option name, so `--format=lon` is still a long listing.
const FORMAT_WORDS: &[&str] = &[
    "across",
    "commas",
    "horizontal",
    "long",
    "single-column",
    "verbose",
    "vertical",
];

/// The entry of `candidates` that `name` abbreviates. `None` when it matches nothing or is
/// ambiguous (`--ign` spans `--ignore` and `--ignore-backups`, `--format=ver` spans `verbose`
/// and `vertical`), both of which real ls rejects. An exact match wins outright, so `--ignore`
/// is not ambiguous with itself.
fn resolve_abbrev(candidates: &[&'static str], name: &str) -> Option<&'static str> {
    if let Some(exact) = candidates.iter().find(|candidate| **candidate == name) {
        return Some(exact);
    }
    let mut matches = candidates.iter().filter(|c| c.starts_with(name));
    let first = matches.next()?;
    matches.next().is_none().then_some(*first)
}

/// Which `ls` the child process will be. The two disagree on short-option grammar outright:
/// GNU's `-I`/`-T`/`-w` take `--ignore`/`--tabsize`/`--width` values, while on BSD all three
/// are booleans and only `-D` takes one (a strftime format). Reading a BSD operand as a value
/// moves it ahead of the `--`, which BSD's non-permuting getopt then lists as a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flavor {
    Gnu,
    Bsd,
}

const HOST_FLAVOR: Flavor = if cfg!(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)) {
    Flavor::Bsd
} else {
    Flavor::Gnu
};

/// GNU ls reads its options with `getopt_long`: short flags cluster, and a long one may be
/// abbreviated to any prefix that names it alone.
const LS_DIALECT: Dialect = Dialect {
    abbreviation: Abbreviation::UniquePrefix,
    ..Dialect::Posix
};

/// GNU ls's short options that take a value: `-I`, `-T` and `-w` take `--ignore`/`--tabsize`/
/// `--width` values.
const GNU_SHORT: &[Flag] = &[
    Flag::short("I").takes(MANDATORY),
    Flag::short("T").takes(MANDATORY),
    Flag::short("w").takes(MANDATORY),
];

/// FreeBSD/macOS `ls(1)`: `-I`/`-T`/`-w` are booleans there, and only `-D` takes a value (a
/// strftime format).
const BSD_SHORT: &[Flag] = &[Flag::short("D").takes(MANDATORY)];

const GNU_GRAMMAR: Grammar = Grammar::new(LS_DIALECT, &[GNU_SHORT, LONG_FLAGS]);
const BSD_GRAMMAR: Grammar = Grammar::new(LS_DIALECT, &[BSD_SHORT, LONG_FLAGS]);

/// The grammar of the `ls` the child process will be.
fn grammar(flavor: Flavor) -> &'static Grammar {
    match flavor {
        Flavor::Gnu => &GNU_GRAMMAR,
        Flavor::Bsd => &BSD_GRAMMAR,
    }
}

/// True if `token` is a short flag spelled as exactly one of `letters` — never a digit run
/// like `-20`, which is one token carrying the whole number.
fn is_short_in(token: &Token<'_>, letters: &[char]) -> bool {
    let mut chars = token.text.chars();
    token.kind == TokenKind::Short
        && matches!((chars.next(), chars.next()), (Some(c), None) if letters.contains(&c))
}

/// `-a`/`--all` and `-A`/`--almost-all` both make ls print dotfiles;
/// in either case RTK must show everything the child listed.
fn shows_dotfiles(tokens: &[Token<'_>]) -> bool {
    tokens
        .iter()
        .any(|t| is_short_in(t, &['a', 'A']) || matches!(t.flag(), Some(&ALL | &ALMOST_ALL)))
}

/// What the user's arguments ask for: how to render the listing, and the argv to hand the
/// child `ls`.
struct LsPlan {
    show_all: bool,
    show_long: bool,
    child_args: Vec<String>,
}

fn plan(args: &[String]) -> LsPlan {
    plan_for(args, HOST_FLAVOR)
}

fn plan_for(args: &[String], flavor: Flavor) -> LsPlan {
    let tokens = arg_tokenizer::tokenize_grammar(args, grammar(flavor));

    let show_all = shows_dotfiles(&tokens);

    // Per `man ls`, the long listing is triggered by `-l` and also implied by
    // `-g`, `-n` (`--numeric-uid-gid`), `-o`, `--full-time` or GNU `--format=long` and
    // `--format=verbose`. In any of those cases we preserve permission info as octal.
    let show_long = tokens.iter().any(|t| {
        is_short_in(t, &['l', 'g', 'n', 'o'])
            || match t.flag() {
                Some(&FORMAT) => matches!(
                    t.value(&tokens)
                        .and_then(|word| resolve_abbrev(FORMAT_WORDS, word)),
                    Some("long" | "verbose")
                ),
                Some(&FULL_TIME | &NUMERIC_UID_GID) => true,
                _ => false,
            }
    });

    LsPlan {
        show_all,
        show_long,
        child_args: build_child_args(&tokens),
    }
}

/// The index of a trailing flag left without the value it requires, if any. Such a flag can only
/// be the user's very last argument — anything after it would have been consumed as its value —
/// so no positional before it can have been `--`-protected.
fn dangling_value_flag(tokens: &[Token<'_>]) -> Option<usize> {
    let index = tokens.len().checked_sub(1)?;
    let last = tokens.get(index)?;
    let spec = last.value_spec()?;
    (spec.attachment != Attachment::AttachedOnly && last.value(tokens).is_none()).then_some(index)
}

/// Rebuilds the user's options as argv for the child `ls`, re-attaching every flag's value to
/// the flag rather than letting it drift into the path list.
fn build_child_args(tokens: &[Token<'_>]) -> Vec<String> {
    // RTK asks for its own long listing, so `-l`/`-a`/`--all` from the user are redundant, and
    // the human-readable ones would pre-format the sizes RTK renders itself. Bare spellings
    // only: `--all=x` is an error the child still has to report.
    let wants_all = tokens.iter().any(|t| is_short_in(t, &['a']) || t.is(&ALL));
    let mut child_args = vec![if wants_all { "-la" } else { "-l" }.to_string()];

    let dangling = dangling_value_flag(tokens);

    for (index, token) in tokens.iter().enumerate() {
        if Some(index) == dangling {
            continue;
        }
        match token.kind {
            TokenKind::Long => match token.value(tokens) {
                Some(value) => child_args.push(format!("--{}={}", token.text, value)),
                None if matches!(token.flag(), Some(&ALL | &HUMAN_READABLE | &SI)) => {}
                None => child_args.push(format!("--{}", token.text)),
            },
            TokenKind::Short => match token.value(tokens) {
                Some(value) => {
                    child_args.push(format!("-{}", token.text));
                    child_args.push(value.to_string());
                }
                None if is_short_in(token, &['l', 'a', 'h']) => {}
                None => child_args.push(format!("-{}", token.text)),
            },
            _ => {}
        }
    }

    // The boundary protects a path the user wrote with their own `--`, or one that merely starts
    // with a dash, from being re-read as flags. A flag still waiting for its value would eat it
    // instead, so that flag goes last and the boundary is dropped — letting the child report the
    // missing argument, which is what real ls does.
    if dangling.is_none() {
        child_args.push("--".to_string());
    }

    let before = child_args.len();
    child_args.extend(
        tokens
            .iter()
            .filter(|t| t.is_free_positional())
            .map(|t| t.text.to_string()),
    );
    if child_args.len() == before {
        child_args.push(".".to_string());
    }

    if let Some(token) = dangling.and_then(|index| tokens.get(index)) {
        let dashes = if token.kind == TokenKind::Long {
            "--"
        } else {
            "-"
        };
        child_args.push(format!("{}{}", dashes, token.text));
    }

    child_args
}

pub fn run(args: &[String], verbose: u8) -> Result<i32> {
    let args = &args_utils::restore_double_dash(args);
    let LsPlan {
        show_all,
        show_long,
        child_args,
    } = plan(args);

    // On Windows (and any host lacking the Unix `ls` binary) fall back to a
    // native Rust listing so `rtk ls` works without coreutils installed.
    if !tool_exists("ls") {
        let mut paths = Vec::new();
        let mut operands_only = false;
        for arg in args {
            if !operands_only && arg == "--" {
                operands_only = true;
            } else if operands_only || !arg.starts_with('-') || arg == "-" {
                paths.push(arg.as_str());
            } else if !(matches!(arg.as_str(), "--all" | "--almost-all" | "--human-readable")
                || (!arg.starts_with("--") && arg[1..].chars().all(|c| "aAlh".contains(c))))
            {
                eprintln!("ls: unsupported native option: {arg}");
                return Ok(2);
            }
        }
        return run_native(&paths, show_all, show_long, verbose);
    }

    let mut cmd = resolved_command("ls");
    cmd.env("LC_ALL", "C");
    cmd.child_args(&child_args);

    let label = if args.is_empty() {
        ".".to_string()
    } else {
        display_args(args)
    };

    let native = native_listing(args);
    let listed = native
        .as_ref()
        .filter(|(stdout, succeeded)| *succeeded || !stdout.is_empty())
        .map(|(stdout, _)| stdout.as_str());

    runner::run_filtered_with_exit(
        cmd,
        "ls",
        &label,
        |raw, code| match (code, &native) {
            (0, _) => render(raw, listed, show_all, show_long, verbose),
            (_, Some((native, _))) => never_worse(native, raw).to_string(),
            (_, None) => raw.to_string(),
        },
        RunOptions::stdout_only().no_trailing_newline(),
    )
}

fn native_listing(args: &[String]) -> Option<(String, bool)> {
    let output = resolved_command("ls")
        .child_args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some((
        String::from_utf8_lossy(&output.stdout).into_owned(),
        output.status.success(),
    ))
}

fn render(raw: &str, native: Option<&str>, show_all: bool, show_long: bool, verbose: u8) -> String {
    let (entries, parsed_count, truncated, filtered) = compact_ls(raw, show_all, show_long);

    // If no lines were parsed (e.g., unrecognized locale), fall back to raw output.
    // This is safer than returning "(empty)" for a non-empty directory.
    let has_real_content = raw
        .lines()
        .any(|l| !l.starts_with("total ") && !l.is_empty() && !is_dotdir(l));
    if parsed_count == 0 && has_real_content {
        return native
            .map_or(raw, |native| never_worse(native, raw))
            .to_string();
    }

    if let Some(native) = native
        && estimate_tokens(&entries) > estimate_tokens(native)
    {
        return native.to_string();
    }

    let mut out = entries;

    if let Some(hint) = hidden_hint(&truncated, &filtered) {
        out.push_str(&hint);
        out.push('\n');
    }

    if verbose > 0 {
        eprintln!(
            "Chars: {} → {} ({}% reduction)",
            raw.len(),
            out.len(),
            if !raw.is_empty() {
                100usize.saturating_sub(out.len() * 100 / raw.len())
            } else {
                0
            }
        );
    }
    match native {
        Some(native) => never_worse(native, &out).to_string(),
        None => out,
    }
}

/// Native `ls` implementation used when the Unix binary is unavailable
/// (e.g. on stock Windows). Synthesizes `ls -la`-style lines from the
/// filesystem and reuses [`compact_ls`] so output matches the spawn path.
///
/// Note: POSIX permission bits don't exist on Windows, so synthetic perms
/// (`drwxr-xr-x` for dirs, `-rw-r--r--` for files) are emitted; the `-l`
/// octal column is therefore approximate on Windows.
fn run_native(paths: &[&str], show_all: bool, show_long: bool, verbose: u8) -> Result<i32> {
    let timer = TimedExecution::start();
    let targets: Vec<&str> = if paths.is_empty() {
        vec!["."]
    } else {
        paths.to_vec()
    };

    let mut files = Vec::new();
    let mut directories = Vec::new();
    let mut exit_code = 0;
    for target in &targets {
        let listing = (|| -> Result<()> {
            let path = std::path::Path::new(target);
            let meta = path.symlink_metadata()?;
            if !meta.is_dir() {
                files.push((*target, native_line(target, path, &meta)?));
                return Ok(());
            }
            let mut entries = Vec::new();
            for entry in path.read_dir()? {
                let entry = entry?;
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("non-UTF-8 filename"))?;
                if !show_all && is_hidden_entry(&entry, &name) {
                    continue;
                }
                let line = native_line(&name, &entry.path(), &entry.path().symlink_metadata()?)?;
                entries.push((name, line));
            }
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            directories.push((
                *target,
                entries
                    .into_iter()
                    .map(|(_, line)| line)
                    .collect::<String>(),
            ));
            Ok(())
        })();
        if let Err(e) = listing {
            eprintln!("ls: {target}: {e}");
            exit_code = 2;
        }
    }

    files.sort_by_key(|(name, _)| *name);
    directories.sort_by_key(|(name, _)| *name);
    let mut blocks = Vec::new();
    if !files.is_empty() {
        blocks.push((
            None,
            files.into_iter().map(|(_, line)| line).collect::<String>(),
        ));
    }
    for (name, lines) in directories {
        blocks.push(((targets.len() > 1).then_some(name), lines));
    }
    let mut filtered = String::new();
    let mut raw = String::new();
    let mut truncated = Vec::new();
    let mut hidden = Vec::new();
    for (header, block) in blocks {
        if let Some(name) = header {
            if !filtered.is_empty() {
                filtered.push('\n');
            }
            filtered.push_str(name);
            filtered.push_str(":\n");
        }
        let (output, _, omitted, noise) = compact_ls(&block, show_all, show_long);
        // A short listing may already cost fewer tokens than adding sizes.
        // Match the external path's guard for single-target listings.
        if targets.len() == 1 && !show_long && omitted.is_empty() && noise.is_empty() {
            let names: String = block
                .lines()
                .filter_map(parse_ls_line)
                .map(|(_, _, _, name)| format!("{name}\n"))
                .collect();
            filtered.push_str(never_worse(&names, &output));
        } else {
            filtered.push_str(&output);
        }
        truncated.extend(omitted);
        hidden.extend(noise);
        raw.push_str(&block);
    }
    if let Some(hint) = hidden_hint(&truncated, &hidden) {
        filtered.push_str(&hint);
        filtered.push('\n');
    }

    if verbose > 0 {
        eprintln!("ls (native): {} target(s)", targets.len());
    }

    print!("{filtered}");
    timer.track(
        &format!("ls {}", display_args(&targets)),
        "rtk ls",
        &raw,
        &filtered,
    );
    Ok(exit_code)
}

/// Whether the native listing (ls and tree) hides `entry` without `-a`.
///
/// On Windows the native path stands in for `Get-ChildItem` (PowerShell's `ls`
/// and `dir` are aliases of it), which hides entries by the Hidden/System
/// attributes, not by a leading dot: `.gitignore` is listed, while `.git`
/// (which git marks Hidden) is not. Elsewhere it is POSIX `ls`.
#[cfg(windows)]
pub(crate) fn is_hidden_entry(entry: &std::fs::DirEntry, _name: &str) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
    entry
        .metadata()
        .is_ok_and(|m| m.file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0)
}

#[cfg(not(windows))]
pub(crate) fn is_hidden_entry(_entry: &std::fs::DirEntry, name: &str) -> bool {
    name.starts_with('.')
}

fn native_line(name: &str, path: &std::path::Path, meta: &std::fs::Metadata) -> Result<String> {
    anyhow::ensure!(
        !name.contains(['\n', '\r']),
        "unsupported newline in filename"
    );
    let name = if meta.is_symlink() {
        format!("{name} -> {}", std::fs::read_link(path)?.display())
    } else {
        name.to_owned()
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        let mut perms = String::from(if meta.is_dir() {
            "d"
        } else if meta.is_symlink() {
            "l"
        } else {
            "-"
        });
        for (i, c) in "rwxrwxrwx".chars().enumerate() {
            perms.push(if mode & (1 << (8 - i)) != 0 { c } else { '-' });
        }
        Ok(format!(
            "{perms} 1 user group {} Jan  1 00:00 {name}\n",
            meta.len()
        ))
    }
    #[cfg(not(unix))]
    {
        Ok(format!(
            "{}\n",
            synth_ls_line(&name, meta.is_dir(), meta.len())
        ))
    }
}

#[cfg(any(not(unix), test))]
/// Build a synthetic `ls -la` line that [`parse_ls_line`] can parse.
/// The date is a fixed valid anchor (not shown in compact output).
fn synth_ls_line(name: &str, is_dir: bool, size: u64) -> String {
    let perms = if is_dir { "drwxr-xr-x" } else { "-rw-r--r--" };
    format!("{perms} 1 user group {size} Jan  1 00:00 {name}")
}

/// Build the recovery hint for entries dropped from the listing —
/// truncated past the display cap and/or RTK-filtered noise.
///
/// Standard RTK pattern: a truncation note plus a one-shot command to
/// retrieve the remaining. The tee file contains ONLY the dropped
/// entries (truncated first, then filtered), so `tail -n +1` (whole
/// file) retrieves nothing the agent has already seen.
fn hidden_hint(truncated: &[String], filtered: &[String]) -> Option<String> {
    if truncated.is_empty() && filtered.is_empty() {
        return None;
    }
    let note = match (truncated.len(), filtered.len()) {
        (0, f) => format!("... ({} filtered)", f),
        (t, 0) => format!("... ({} more)", t),
        (t, f) => format!("... ({} more, {} filtered)", t, f),
    };
    let mut hidden_only = String::new();
    for line in truncated.iter().chain(filtered) {
        hidden_only.push_str(line);
        hidden_only.push('\n');
    }
    match crate::core::tee::force_tee_tail_hint(&hidden_only, "ls-hidden", 1) {
        Some(tee_hint) => Some(format!("{}\n{}", note, tee_hint)),
        None => Some(note),
    }
}

/// Format bytes into human-readable size
fn human_size(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1}M", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1}K", bytes as f64 / 1024.0)
    } else {
        format!("{}B", bytes)
    }
}

/// Parse a single `ls -la` line, returning `(file_type_char, perms, size, name)`.
///
/// `perms` is the raw 10-char string from ls (e.g. `-rw-r--r--`); use
/// [`perms_to_octal`] to render it.
///
/// Uses the date field as a stable anchor — the date format in `ls -la` is
/// always three tokens (`Mon DD HH:MM` or `Mon DD  YYYY`), so we locate it
/// with a regex, then extract size (rightmost number before the date) and
/// filename (everything after the date). This handles owner/group names that
/// contain spaces, which break the old fixed-column approach.
fn parse_ls_line(line: &str) -> Option<(char, String, u64, String)> {
    // Skip . and .. entries before date parsing (works for non-English locales too)
    if is_dotdir(line) {
        return None;
    }

    let date_match = LS_DATE_RE.find(line)?;
    let name = line[date_match.end()..].to_string();

    let before_date = &line[..date_match.start()];
    let before_parts: Vec<&str> = before_date.split_whitespace().collect();
    if before_parts.len() < 4 {
        return None;
    }

    let perms = before_parts[0].to_string();
    let file_type = perms.chars().next()?;

    // Size is the rightmost parseable number before the date.
    // nlinks is also numeric but appears earlier; scanning from the end
    // guarantees we hit the size field first.
    let mut size: u64 = 0;
    for part in before_parts.iter().rev() {
        if let Ok(s) = part.parse::<u64>() {
            size = s;
            break;
        }
    }

    Some((file_type, perms, size, name))
}

/// Returns true if the line represents a . or .. directory entry.
///
/// POSIX.1-2017 (IEEE Std 1003.1) specifies that each directory contains
/// entries for "." (the directory itself) and ".." (its parent). These entries
/// always appear in `ls -la` output and are skipped during parsing since they
/// carry no meaningful content for token reduction.
fn is_dotdir(line: &str) -> bool {
    line.trim().ends_with('.') || line.trim().ends_with("..")
}

/// Convert an `ls`-style permission string (e.g. `-rw-r--r--`, `drwxr-xr-x`,
/// `-rwsr-xr-t`) into octal notation (e.g. `644`, `755`, `4755`).
///
/// Returns `None` if the input does not look like a permission field.
/// Special bits (setuid/setgid/sticky) are encoded as a leading 4th digit when
/// any are set; otherwise we emit a 3-digit value to stay compact.
fn perms_to_octal(perms: &str) -> Option<String> {
    if perms.len() < 10 || !perms.is_ascii() {
        return None;
    }
    let b = perms.as_bytes();

    fn perm_value(read: bool, write: bool, exec: bool) -> u32 {
        ((read as u32) << 2) | ((write as u32) << 1) | (exec as u32)
    }

    let owner_x = matches!(b[3], b'x' | b's');
    let group_x = matches!(b[6], b'x' | b's');
    let other_x = matches!(b[9], b'x' | b't');

    let owner = perm_value(b[1] == b'r', b[2] == b'w', owner_x);
    let group = perm_value(b[4] == b'r', b[5] == b'w', group_x);
    let other = perm_value(b[7] == b'r', b[8] == b'w', other_x);

    let setuid = matches!(b[3], b's' | b'S');
    let setgid = matches!(b[6], b's' | b'S');
    let sticky = matches!(b[9], b't' | b'T');
    let special = perm_value(setuid, setgid, sticky);

    if special > 0 {
        Some(format!("{}{}{}{}", special, owner, group, other))
    } else {
        Some(format!("{}{}{}", owner, group, other))
    }
}

/// Parse ls -la output into compact format.
///
/// Without `show_long`:
///   name/        (dirs)
///   name         (files)
///
/// With `show_long` (user passed `-l`):
///   755  name/        (dirs)
///   644  name  size   (files)
///
/// Returns (entries, parsed_count, truncated, filtered) so caller can emit
/// a recovery hint when anything was dropped.
/// parsed_count tracks how many non-header lines were successfully parsed.
/// truncated holds compact lines beyond the CAP_INVENTORY display cap.
/// filtered holds the display name of each entry RTK removed from view
/// (noise dirs without -a/-A as `name/`, plus raw unparsable non-dotdir
/// lines).
/// If parsed_count == 0 but raw had content, caller should fall back to raw output.
fn compact_ls(
    raw: &str,
    show_all: bool,
    show_long: bool,
) -> (String, usize, Vec<String>, Vec<String>) {
    let mut dirs: Vec<(String, Option<String>)> = Vec::new(); // (name, octal_perms)
    let mut files: Vec<(String, String, Option<String>)> = Vec::new(); // (name, size, octal_perms)
    let mut lines_seen: usize = 0;
    let mut parsed_count: usize = 0;
    let mut dotdirs: usize = 0;
    let mut filtered: Vec<String> = Vec::new();

    for line in raw.lines() {
        if line.starts_with("total ") || line.is_empty() {
            continue;
        }
        lines_seen += 1;

        let Some((file_type, perms, size, name)) = parse_ls_line(line) else {
            if is_dotdir(line) {
                dotdirs += 1;
            } else {
                filtered.push(line.trim().to_string());
            }
            continue;
        };
        parsed_count += 1;

        // Filter noise dirs unless dotfiles were requested; every entry the
        // child printed and RTK drops is recorded so the hint can recover it.
        if !show_all && NOISE_DIRS.iter().any(|noise| name == *noise) {
            filtered.push(format!("{}/", name));
            continue;
        }

        // Only parse perms when the user actually wants the long listing —
        // skip the work otherwise.
        let octal = if show_long {
            perms_to_octal(&perms)
        } else {
            None
        };

        if file_type == 'd' {
            dirs.push((name, octal));
        } else {
            // Regular files, symlinks, character/block devices, pipes, sockets
            files.push((name, human_size(size), octal));
        }
    }

    if dirs.is_empty() && files.is_empty() {
        if lines_seen > 0 && parsed_count == 0 {
            if dotdirs == lines_seen {
                // Only . and .. entries (empty directory)
                return ("(empty)\n".to_string(), 0, Vec::new(), Vec::new());
            }
            // Real content that couldn't be parsed (e.g., non-English locale)
            return (String::new(), 0, Vec::new(), Vec::new());
        }
        // Everything parsed was filtered out (e.g., only noise dirs) —
        // keep filtered so the caller can still emit a recovery hint.
        return ("(empty)\n".to_string(), parsed_count, Vec::new(), filtered);
    }

    // Dirs first, then files — one compact line each
    let mut all_lines: Vec<String> = Vec::with_capacity(dirs.len() + files.len());
    for (name, octal) in &dirs {
        all_lines.push(match octal {
            Some(octal) => format!("{}  {}/", octal, name),
            None => format!("{}/", name),
        });
    }
    for (name, size, octal) in &files {
        all_lines.push(match (show_long, octal) {
            (false, _) => name.clone(),
            (true, Some(octal)) => format!("{}  {}  {}", octal, name, size),
            (true, None) => format!("{}  {}", name, size),
        });
    }

    // Cap the displayed listing; the rest is recoverable via the tee hint.
    let truncated = if all_lines.len() > CAP_INVENTORY {
        all_lines.split_off(CAP_INVENTORY)
    } else {
        Vec::new()
    };

    let mut entries = String::new();
    for line in &all_lines {
        entries.push_str(line);
        entries.push('\n');
    }

    (entries, parsed_count, truncated, filtered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::arg_tokenizer::{TakesValueRow, assert_takes_value_table};

    /// The long options both flavours share: every one GNU ls has, with the spec each takes.
    const LONG_ROWS: [TakesValueRow; 3] = [
        (
            TokenKind::Long,
            &[
                "all",
                "almost-all",
                "author",
                "context",
                "dereference",
                "dereference-command-line",
                "dereference-command-line-symlink-to-dir",
                "directory",
                "dired",
                "escape",
                "file-type",
                "full-time",
                "group-directories-first",
                "help",
                "hide-control-chars",
                "human-readable",
                "ignore-backups",
                "inode",
                "kibibytes",
                "literal",
                "no-group",
                "numeric-uid-gid",
                "quote-name",
                "recursive",
                "reverse",
                "show-control-chars",
                "si",
                "size",
                "version",
                "zero",
            ],
            None,
        ),
        (
            TokenKind::Long,
            &["classify", "color", "hyperlink"],
            Some(WHEN),
        ),
        (
            TokenKind::Long,
            &[
                "block-size",
                "format",
                "hide",
                "ignore",
                "indicator-style",
                "quoting-style",
                "sort",
                "tabsize",
                "time",
                "time-style",
                "width",
            ],
            Some(MANDATORY),
        ),
    ];

    #[test]
    fn test_grammars_match_their_tables() {
        let flavours: [(&Grammar, TakesValueRow); 2] = [
            (
                &GNU_GRAMMAR,
                (TokenKind::Short, &["I", "T", "w"], Some(MANDATORY)),
            ),
            (&BSD_GRAMMAR, (TokenKind::Short, &["D"], Some(MANDATORY))),
        ];
        for (grammar, short) in flavours {
            let mut table = LONG_ROWS.to_vec();
            table.push(short);
            assert_takes_value_table(grammar, &table);
        }
    }

    #[test]
    fn native_listing_hides_by_the_platform_rule() {
        let dir = tempfile::tempdir().expect("tempdir");
        for name in [".gitignore", "plain.txt", "hid.txt"] {
            std::fs::write(dir.path().join(name), "x").expect("write fixture");
        }
        #[cfg(windows)]
        {
            let status = std::process::Command::new("attrib")
                .arg("+h")
                .arg(dir.path().join("hid.txt"))
                .status()
                .expect("run attrib");
            assert!(status.success());
        }
        let mut hidden: Vec<String> = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                is_hidden_entry(&e, &name).then_some(name)
            })
            .collect();
        hidden.sort();
        // Windows follows Get-ChildItem (Hidden attribute), elsewhere POSIX ls (leading dot).
        #[cfg(windows)]
        assert_eq!(hidden, vec!["hid.txt"]);
        #[cfg(not(windows))]
        assert_eq!(hidden, vec![".gitignore"]);
    }

    #[test]
    fn test_synth_ls_line_parses() {
        // A synthetic native line must be parseable by parse_ls_line.
        let line = synth_ls_line("constants.rs", false, 542);
        let parsed = parse_ls_line(&line).expect("synth line should parse");
        let (file_type, _perms, size, name) = parsed;
        assert_eq!(file_type, '-');
        assert_eq!(size, 542);
        assert_eq!(name, "constants.rs");
    }

    #[test]
    fn test_synth_ls_line_dir() {
        let line = synth_ls_line("src", true, 0);
        let (file_type, _perms, _size, name) = parse_ls_line(&line).expect("dir line parses");
        assert_eq!(file_type, 'd');
        assert_eq!(name, "src");
    }

    #[test]
    fn test_native_raw_round_trips_through_compact_ls() {
        // Simulate native run_native output and verify compact_ls compresses it.
        let mut raw = String::new();
        raw.push_str(&synth_ls_line("src", true, 0));
        raw.push('\n');
        raw.push_str(&synth_ls_line("Cargo.toml", false, 1234));
        raw.push('\n');
        let (entries, parsed, _, _) = compact_ls(&raw, false, true);
        assert_eq!(parsed, 2);
        assert!(entries.contains("src/"));
        assert!(entries.contains("Cargo.toml"));
        assert!(entries.contains("1.2K"));
    }

    #[test]
    fn test_compact_basic() {
        let input = "total 48\n\
                     drwxr-xr-x  2 user  staff    64 Jan  1 12:00 .\n\
                     drwxr-xr-x  2 user  staff    64 Jan  1 12:00 ..\n\
                     drwxr-xr-x  2 user  staff    64 Jan  1 12:00 src\n\
                     -rw-r--r--  1 user  staff  1234 Jan  1 12:00 Cargo.toml\n\
                     -rw-r--r--  1 user  staff  5678 Jan  1 12:00 README.md\n";
        let (entries, _parsed, _truncated, _hidden) = compact_ls(input, false, false);
        assert!(entries.contains("src/"));
        assert!(entries.contains("Cargo.toml"));
        assert!(entries.contains("README.md"));
        assert!(!entries.contains("1.2K"));
        assert!(!entries.contains("5.5K"));
        assert!(!entries.contains("drwx")); // no permissions
        assert!(!entries.contains("staff")); // no group
        assert!(!entries.contains("total")); // no total
        assert!(!entries.contains("\n.\n")); // no . entry
        assert!(!entries.contains("\n..\n")); // no .. entry
    }

    #[test]
    fn test_compact_filters_noise() {
        let input = "total 8\n\
                     drwxr-xr-x  2 user  staff  64 Jan  1 12:00 node_modules\n\
                     drwxr-xr-x  2 user  staff  64 Jan  1 12:00 .git\n\
                     drwxr-xr-x  2 user  staff  64 Jan  1 12:00 target\n\
                     drwxr-xr-x  2 user  staff  64 Jan  1 12:00 src\n\
                     -rw-r--r--  1 user  staff  100 Jan  1 12:00 main.rs\n";
        let (entries, _parsed, _truncated, _hidden) = compact_ls(input, false, false);
        assert!(!entries.contains("node_modules"));
        assert!(!entries.contains(".git"));
        assert!(!entries.contains("target"));
        assert!(entries.contains("src/"));
        assert!(entries.contains("main.rs"));
    }

    #[test]
    fn test_compact_hidden_noise_dirs() {
        let input = "total 8\n\
                     drwxr-xr-x  2 user  staff  64 Jan  1 12:00 node_modules\n\
                     drwxr-xr-x  2 user  staff  64 Jan  1 12:00 .git\n\
                     drwxr-xr-x  2 user  staff  64 Jan  1 12:00 target\n\
                     drwxr-xr-x  2 user  staff  64 Jan  1 12:00 src\n\
                     -rw-r--r--  1 user  staff  100 Jan  1 12:00 main.rs\n";
        let (_entries, _parsed, _truncated, hidden) = compact_ls(input, false, false);
        assert_eq!(
            hidden,
            vec!["node_modules/", ".git/", "target/"],
            "every noise dir the child printed is recorded"
        );

        let (_entries, _parsed, _truncated, hidden_all) = compact_ls(input, true, false);
        assert!(hidden_all.is_empty(), "-a shows noise dirs, nothing hidden");
    }

    #[test]
    fn test_compact_hidden_unparsable_line() {
        // A non-dotdir line the date regex can't parse is silently dropped —
        // it must be collected as hidden so the caller emits a recovery hint.
        let input = "total 8\n\
                     -rw-r--r--  1 user  staff  100 Jan  1 12:00 main.rs\n\
                     garbage line without date anchor\n";
        let (entries, _parsed, _truncated, hidden) = compact_ls(input, false, false);
        assert!(entries.contains("main.rs"));
        assert_eq!(hidden, vec!["garbage line without date anchor"]);
    }

    #[test]
    fn test_compact_hidden_clean_listing() {
        let input = "total 8\n\
                     drwxr-xr-x  2 user  staff  64 Jan  1 12:00 src\n\
                     -rw-r--r--  1 user  staff  100 Jan  1 12:00 main.rs\n";
        let (_entries, _parsed, _truncated, hidden) = compact_ls(input, false, false);
        assert!(hidden.is_empty(), "nothing dropped, no hint expected");
    }

    #[test]
    fn test_compact_only_noise_dirs_keeps_hidden() {
        // Directory containing only noise dirs: output collapses to (empty),
        // but RTK-filtered entries must survive so the agent knows they exist.
        let input = "total 8\n\
                     drwxr-xr-x  2 user  staff  64 Jan  1 12:00 node_modules\n\
                     drwxr-xr-x  2 user  staff  64 Jan  1 12:00 .git\n";
        let (entries, parsed, _truncated, hidden) = compact_ls(input, false, false);
        assert_eq!(entries, "(empty)\n");
        assert_eq!(parsed, 2);
        assert_eq!(hidden, vec!["node_modules/", ".git/"]);
    }

    #[test]
    fn test_shows_dotfiles_flags() {
        assert!(plan_of(&["-a"]).show_all);
        assert!(plan_of(&["-A"]).show_all);
        assert!(plan_of(&["-lA", "."]).show_all);
        assert!(plan_of(&["--all"]).show_all);
        assert!(plan_of(&["--almost-all"]).show_all);
        assert!(!plan_of(&["-l", "."]).show_all);
        assert!(!plan_of(&["--author"]).show_all);
    }

    /// Pins the GNU grammar regardless of the host, so these expectations describe one `ls`
    /// rather than whichever one the test machine ships.
    fn plan_of(args: &[&str]) -> LsPlan {
        plan_flavored(args, Flavor::Gnu)
    }

    fn plan_bsd(args: &[&str]) -> LsPlan {
        plan_flavored(args, Flavor::Bsd)
    }

    fn plan_flavored(args: &[&str], flavor: Flavor) -> LsPlan {
        plan_for(
            &args.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
            flavor,
        )
    }

    #[test]
    fn test_plan_double_dash_makes_following_arg_a_path() {
        let p = plan_of(&["--", "-al"]);
        assert_eq!(p.child_args, vec!["-l", "--", "-al"]);
        assert!(!p.show_all);
        assert!(!p.show_long);
    }

    #[test]
    fn test_plan_keeps_flag_value_with_its_flag_when_a_path_comes_first() {
        let p = plan_of(&["dir", "-I", "pattern"]);
        assert_eq!(p.child_args, vec!["-l", "-I", "pattern", "--", "dir"]);
    }

    #[test]
    fn test_plan_flag_value_looking_like_a_flag_is_not_read_as_one() {
        let p = plan_of(&["-I", "-al"]);
        assert_eq!(p.child_args, vec!["-l", "-I", "-al", "--", "."]);
        assert!(!p.show_all);
        assert!(!p.show_long);
    }

    #[test]
    fn test_plan_separate_format_value_implies_long_listing() {
        assert!(plan_of(&["--format", "long"]).show_long);
        assert!(plan_of(&["--format=long"]).show_long);
        assert!(plan_of(&["--format", "verbose"]).show_long);
        assert!(!plan_of(&["--format", "across"]).show_long);
    }

    #[test]
    fn test_plan_numeric_uid_gid_implies_long_listing_in_every_spelling() {
        for args in [&["-n"][..], &["--numeric-uid-gid"], &["--numeric"]] {
            assert!(plan_of(args).show_long, "{args:?}");
        }
    }

    #[test]
    fn test_plan_full_time_implies_long_listing() {
        assert!(plan_of(&["--full-time"]).show_long);
        assert!(plan_bsd(&["--full-time"]).show_long);
    }

    #[test]
    fn test_plan_color_optional_value_leaves_next_arg_a_path() {
        // `ls --color always` lists a file named `always`; the value only ever attaches.
        let p = plan_of(&["--color", "always"]);
        assert_eq!(p.child_args, vec!["-l", "--color", "--", "always"]);
        assert_eq!(
            plan_of(&["--color=always"]).child_args,
            vec!["-l", "--color=always", "--", "."]
        );
    }

    #[test]
    fn test_plan_resolves_unambiguous_long_abbreviation() {
        // Real `ls --sor time` sorts by time, so the value must not become a path.
        let p = plan_of(&["--sor", "time", "dir"]);
        assert_eq!(p.child_args, vec!["-l", "--sor=time", "--", "dir"]);
        assert!(plan_of(&["--forma", "long"]).show_long);
        assert!(plan_of(&["--alm"]).show_all);
    }

    #[test]
    fn test_plan_leaves_ambiguous_abbreviation_for_ls_to_reject() {
        // `--ign` spans --ignore and --ignore-backups; ls errors, so RTK must not guess.
        let p = plan_of(&["--ign", "beta*"]);
        assert_eq!(p.child_args, vec!["-l", "--ign", "--", "beta*"]);
    }

    #[test]
    fn test_plan_short_cluster_still_expands() {
        let p = plan_of(&["-la"]);
        assert_eq!(p.child_args, vec!["-la", "--", "."]);
        assert!(p.show_all);
        assert!(p.show_long);
        let almost = plan_of(&["-lA"]);
        assert_eq!(almost.child_args, vec!["-l", "-A", "--", "."]);
        assert!(almost.show_all);
        // -h is dropped because RTK renders sizes itself; -1 is a flag, not a digit-run value.
        assert_eq!(plan_of(&["-lh1"]).child_args, vec!["-l", "-1", "--", "."]);
    }

    #[test]
    fn test_plan_defaults_to_current_dir() {
        assert_eq!(plan_of(&[]).child_args, vec!["-l", "--", "."]);
    }

    #[test]
    fn test_host_flavor_follows_the_target() {
        let expected = if cfg!(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        )) {
            Flavor::Bsd
        } else {
            Flavor::Gnu
        };
        assert_eq!(HOST_FLAVOR, expected);
    }

    #[test]
    fn test_plan_bsd_boolean_short_flags_do_not_eat_the_path() {
        // -I/-T/-w are booleans on BSD, so the path must stay behind the `--`; ahead of it,
        // BSD's non-permuting getopt would list `--` and the current directory too.
        assert_eq!(
            plan_bsd(&["-lT", "/tmp"]).child_args,
            vec!["-l", "-T", "--", "/tmp"]
        );
        assert_eq!(
            plan_bsd(&["-lw", "/tmp"]).child_args,
            vec!["-l", "-w", "--", "/tmp"]
        );
        assert_eq!(
            plan_bsd(&["-lI", "/tmp"]).child_args,
            vec!["-l", "-I", "--", "/tmp"]
        );
    }

    #[test]
    fn test_plan_bsd_date_format_flag_keeps_its_value() {
        assert_eq!(
            plan_bsd(&["-D", "%F", "/tmp"]).child_args,
            vec!["-l", "-D", "%F", "--", "/tmp"]
        );
    }

    #[test]
    fn test_plan_long_flag_with_a_rejected_value_is_still_forwarded() {
        // `--all=x` is an error real ls reports with exit 2; dropping it as if it were a bare
        // `--all` would turn that into a successful listing.
        assert_eq!(
            plan_of(&["--all=x"]).child_args,
            vec!["-la", "--all=x", "--", "."]
        );
        assert_eq!(plan_of(&["--all"]).child_args, vec!["-la", "--", "."]);
    }

    #[test]
    fn test_plan_drops_human_readable_long_aliases() {
        // They pre-format sizes RTK renders itself, leaving `200K` where a byte count belongs.
        assert_eq!(
            plan_of(&["--human-readable", "big.bin"]).child_args,
            vec!["-l", "--", "big.bin"]
        );
        assert_eq!(plan_of(&["--si"]).child_args, vec!["-l", "--", "."]);
        assert_eq!(plan_of(&["-h"]).child_args, vec!["-l", "--", "."]);
    }

    #[test]
    fn test_plan_resolves_abbreviated_format_value() {
        assert!(plan_of(&["--format=lon"]).show_long);
        assert!(plan_of(&["--format", "verb"]).show_long);
        assert!(!plan_of(&["--format=acr"]).show_long);
        // `ver` spans verbose and vertical: ambiguous, as real ls reports.
        assert!(!plan_of(&["--format=ver"]).show_long);
    }

    #[test]
    fn test_plan_flag_awaiting_a_value_goes_last_instead_of_eating_the_boundary() {
        // Ahead of the `--` these swallow it, so ls reports a bad argument value instead of the
        // missing one; last, the child sees no value at all and says so.
        assert_eq!(
            plan_of(&["-a", "--indicator-style"]).child_args,
            vec!["-la", ".", "--indicator-style"]
        );
        assert_eq!(plan_of(&["sub", "-I"]).child_args, vec!["-l", "sub", "-I"]);
        // An optional-value flag is not waiting for anything.
        assert_eq!(
            plan_of(&["--color"]).child_args,
            vec!["-l", "--color", "--", "."]
        );
    }

    #[test]
    fn test_compact_records_dot_noise_dir_when_child_printed_it() {
        // Child ran with -A but RTK was told not to show all: the dot noise
        // dir must be recorded, never silently vanish.
        let input = "total 8\n\
                     drwxr-xr-x  2 user  staff  64 Jan  1 12:00 .git\n\
                     drwxr-xr-x  2 user  staff  64 Jan  1 12:00 node_modules\n\
                     -rw-r--r--  1 user  staff  100 Jan  1 12:00 README.md\n";
        let (entries, _parsed, _truncated, filtered) = compact_ls(input, false, false);
        assert!(!entries.contains(".git"));
        assert_eq!(filtered, vec![".git/", "node_modules/"]);
    }

    #[test]
    fn test_hidden_hint_none_when_empty() {
        assert!(hidden_hint(&[], &[]).is_none());
    }

    #[test]
    fn test_hidden_hint_truncation_note_and_one_shot_command() {
        let noise = vec!["node_modules/".to_string(), "target/".to_string()];
        let hint = hidden_hint(&[], &noise).expect("hint for hidden entries");
        assert!(hint.starts_with("... (2 filtered)"));
        assert!(
            !hint.contains("use -a"),
            "standard ls flags are not RTK's job to teach: {hint}"
        );
        assert!(
            !hint.contains("full output"),
            "must not point at already-seen output: {hint}"
        );
        // Recovery availability depends on environment; when present the hint
        // is the standard one-shot retrieval command over the hidden entries.
        if hint.lines().count() > 1 {
            assert!(
                hint.contains("[see remaining: tail -n +1 ")
                    || hint.contains("hidden: rtk recall "),
                "recovery hint must be a standard retrieval form: {hint}"
            );
        }
    }

    #[test]
    fn test_hidden_hint_note_variants() {
        let t = vec!["x  1B".to_string()];
        let f = vec!["target/".to_string()];
        assert!(
            hidden_hint(&t, &[])
                .expect("hint")
                .starts_with("... (1 more)")
        );
        assert!(
            hidden_hint(&[], &f)
                .expect("hint")
                .starts_with("... (1 filtered)")
        );
        assert!(
            hidden_hint(&t, &f)
                .expect("hint")
                .starts_with("... (1 more, 1 filtered)")
        );
    }

    #[test]
    fn test_compact_truncates_past_cap() {
        let mut input = String::from("total 0\n");
        for i in 0..60 {
            input.push_str(&format!(
                "-rw-r--r--  1 user  staff  100 Jan  1 12:00 file{:02}.txt\n",
                i
            ));
        }
        let (entries, _parsed, truncated, _hidden) = compact_ls(&input, false, false);
        assert_eq!(entries.lines().count(), CAP_INVENTORY);
        assert_eq!(truncated.len(), 60 - CAP_INVENTORY);
        assert!(entries.contains("file00.txt"));
        assert!(!entries.contains("file59.txt"));
        assert!(
            truncated.iter().any(|l| l.contains("file59.txt")),
            "overflow entries must be recoverable via the tee file"
        );
    }

    #[test]
    fn test_compact_no_truncation_under_cap() {
        let input = "total 8\n\
                     drwxr-xr-x  2 user  staff  64 Jan  1 12:00 src\n\
                     -rw-r--r--  1 user  staff  100 Jan  1 12:00 main.rs\n";
        let (_entries, _parsed, truncated, _hidden) = compact_ls(input, false, false);
        assert!(truncated.is_empty());
    }

    #[test]
    fn test_compact_show_all() {
        let input = "total 8\n\
                     drwxr-xr-x  2 user  staff  64 Jan  1 12:00 .git\n\
                     drwxr-xr-x  2 user  staff  64 Jan  1 12:00 src\n";
        let (entries, _parsed, _truncated, _hidden) = compact_ls(input, true, false);
        assert!(entries.contains(".git/"));
        assert!(entries.contains("src/"));
    }

    #[test]
    fn test_compact_empty() {
        let input = "total 0\n";
        let (entries, _parsed, _truncated, _hidden) = compact_ls(input, false, false);
        assert_eq!(entries, "(empty)\n");
    }

    #[test]
    fn test_compact_empty_chinese_locale() {
        let input = "total 8\n\
                     drwxr-xr-x  2 user user  4096  1月  1 12:00 .\n\
                     drwxr-xr-x 16 user user 20480  1月  1 12:00 ..\n";
        let (entries, parsed_count, _truncated, _hidden) = compact_ls(input, false, false);
        assert_eq!(parsed_count, 0);
        assert_eq!(entries, "(empty)\n");
    }

    #[test]
    fn test_compact_empty_english_locale() {
        let input = "total 0\n\
                     drwxr-xr-x  2 lumin  wheel  64 Apr 23 00:37 .\n\
                     drwxr-xr-x 16 root  wheel 164576 Apr 23 00:37 ..\n";
        let (entries, parsed_count, _truncated, _hidden) = compact_ls(input, false, false);
        assert_eq!(parsed_count, 0);
        assert_eq!(entries, "(empty)\n");
    }

    #[test]
    fn test_human_size() {
        assert_eq!(human_size(0), "0B");
        assert_eq!(human_size(500), "500B");
        assert_eq!(human_size(1024), "1.0K");
        assert_eq!(human_size(1234), "1.2K");
        assert_eq!(human_size(1_048_576), "1.0M");
        assert_eq!(human_size(2_500_000), "2.4M");
    }

    #[test]
    fn test_compact_handles_filenames_with_spaces() {
        let input = "total 8\n\
                     -rw-r--r--  1 user  staff  1234 Jan  1 12:00 my file.txt\n";
        let (entries, _parsed, _truncated, _hidden) = compact_ls(input, false, false);
        assert!(entries.contains("my file.txt"));
    }

    #[test]
    fn test_compact_symlinks() {
        let input = "total 8\n\
                     lrwxr-xr-x  1 user  staff  10 Jan  1 12:00 link -> target\n";
        let (entries, _parsed, _truncated, _hidden) = compact_ls(input, false, false);
        assert!(entries.contains("link -> target"));
    }

    #[test]
    fn test_entries_no_summary() {
        // No summary line anywhere — pure entries (agent-first output)
        let input = "total 48\n\
                     drwxr-xr-x  2 user  staff    64 Jan  1 12:00 src\n\
                     -rw-r--r--  1 user  staff  1234 Jan  1 12:00 main.rs\n";
        let (entries, _parsed, _truncated, _hidden) = compact_ls(input, false, false);
        assert!(
            !entries.contains("Summary:"),
            "entries must not contain summary"
        );
    }

    #[test]
    fn test_pipe_line_count() {
        // Simulates: rtk ls | wc -l
        // Entries should have exactly 1 line per file/dir, no extra blank or summary
        let input = "total 48\n\
                     drwxr-xr-x  2 user  staff    64 Jan  1 12:00 src\n\
                     -rw-r--r--  1 user  staff  1234 Jan  1 12:00 main.rs\n\
                     -rw-r--r--  1 user  staff  5678 Jan  1 12:00 lib.rs\n";
        let (entries, _parsed, _truncated, _hidden) = compact_ls(input, false, false);
        let line_count = entries.lines().count();
        assert_eq!(
            line_count, 3,
            "pipe should see exactly 3 lines (1 dir + 2 files), got {}",
            line_count
        );
    }

    // Regression test for #948: owner/group with spaces breaks fixed-column parsing
    #[test]
    fn test_compact_multiline_group() {
        let input = "total 8\n\
                     -rw-r--r--  1 fjeanne utilisa. du domaine    0 Mar 31 16:18 empty.txt\n\
                     -rw-r--r--  1 fjeanne utilisa. du domaine 1234 Mar 31 16:18 data.json\n";
        let (entries, _parsed, _truncated, _hidden) = compact_ls(input, false, true);
        assert!(
            entries.contains("empty.txt"),
            "should contain 'empty.txt', got: {entries}"
        );
        assert!(
            entries.contains("data.json"),
            "should contain 'data.json', got: {entries}"
        );
        assert!(
            !entries.contains("16:18"),
            "time should not leak into filename, got: {entries}"
        );
        assert!(
            entries.contains("0B"),
            "empty.txt should show 0B, got: {entries}"
        );
        assert!(
            entries.contains("1.2K"),
            "data.json should show 1.2K (1234 bytes), got: {entries}"
        );
    }

    #[test]
    fn test_compact_year_format_date() {
        // Some systems show year instead of time for old files
        let input = "total 8\n\
                     -rw-r--r--  1 user staff  5678 Dec 25  2024 archive.tar\n";
        let (entries, _parsed, _truncated, _hidden) = compact_ls(input, false, true);
        assert!(
            entries.contains("archive.tar"),
            "should contain filename, got: {entries}"
        );
        assert!(entries.contains("5.5K"), "should show 5.5K, got: {entries}");
    }

    #[test]
    fn test_parse_ls_line_basic() {
        let (ft, perms, size, name) =
            parse_ls_line("-rw-r--r--  1 user staff 1234 Jan  1 12:00 file.txt").unwrap();
        assert_eq!(ft, '-');
        assert_eq!(perms, "-rw-r--r--");
        assert_eq!(size, 1234);
        assert_eq!(name, "file.txt");
    }

    #[test]
    fn test_parse_ls_line_multiline_group() {
        let (ft, perms, size, name) =
            parse_ls_line("-rw-r--r--  1 fjeanne utilisa. du domaine 0 Mar 31 16:18 empty.txt")
                .unwrap();
        assert_eq!(ft, '-');
        assert_eq!(perms, "-rw-r--r--");
        assert_eq!(size, 0);
        assert_eq!(name, "empty.txt");
    }

    #[test]
    fn test_parse_ls_line_dir_with_space_in_group() {
        let (ft, perms, size, name) =
            parse_ls_line("drwxr-xr-x  2 fjeanne utilisa. du domaine 64 Mar 31 16:18 my dir")
                .unwrap();
        assert_eq!(ft, 'd');
        assert_eq!(perms, "drwxr-xr-x");
        assert_eq!(size, 64);
        assert_eq!(name, "my dir");
    }

    #[test]
    fn test_parse_ls_line_symlink() {
        let (ft, perms, size, name) =
            parse_ls_line("lrwxr-xr-x  1 user staff 10 Jan  1 12:00 link -> target").unwrap();
        assert_eq!(ft, 'l');
        assert_eq!(perms, "lrwxr-xr-x");
        assert_eq!(size, 10);
        assert_eq!(name, "link -> target");
    }

    #[test]
    fn test_compact_device_files() {
        // Regression test for #844: `rtk ls /dev/ttyACM*` returned "(empty)"
        // because character devices (type 'c') were not handled by compact_ls.
        let input = "crw-rw----  1 root  dialout  166, 0 Apr 22 09:46 /dev/ttyACM0\n";
        let (entries, _parsed, _truncated, _hidden) = compact_ls(input, false, false);
        assert!(
            entries.contains("/dev/ttyACM0"),
            "should contain device file, got: {entries}"
        );
        assert!(!entries.contains("(empty)"), "should not be empty");
    }

    #[test]
    fn test_compact_device_files_macos_hex_size() {
        // macOS shows device major/minor as hex (e.g. 0x2000000)
        let input = "crw-rw-rw-  1 root  wheel  0x2000000 Mar 31 19:25 /dev/tty\n";
        let (entries, _parsed, _truncated, _hidden) = compact_ls(input, false, false);
        assert!(
            entries.contains("/dev/tty"),
            "should contain device file, got: {entries}"
        );
    }

    #[test]
    fn test_compact_block_device() {
        let input = "brw-rw----  1 root  disk  8, 0 Apr 22 09:46 /dev/sda\n";
        let (entries, _parsed, _truncated, _hidden) = compact_ls(input, false, false);
        assert!(
            entries.contains("/dev/sda"),
            "should contain block device, got: {entries}"
        );
    }

    #[test]
    fn test_parse_ls_line_returns_none_for_total() {
        assert!(parse_ls_line("total 48").is_none());
    }

    #[test]
    fn test_parse_ls_line_year_format() {
        let (ft, perms, size, name) =
            parse_ls_line("-rw-r--r--  1 user staff 5678 Dec 25  2024 old.tar.gz").unwrap();
        assert_eq!(ft, '-');
        assert_eq!(perms, "-rw-r--r--");
        assert_eq!(size, 5678);
        assert_eq!(name, "old.tar.gz");
    }

    #[test]
    fn test_perms_to_octal_common() {
        assert_eq!(perms_to_octal("-rw-r--r--").as_deref(), Some("644"));
        assert_eq!(perms_to_octal("-rwxr-xr-x").as_deref(), Some("755"));
        assert_eq!(perms_to_octal("drwxr-xr-x").as_deref(), Some("755"));
        assert_eq!(perms_to_octal("-rw-------").as_deref(), Some("600"));
        assert_eq!(perms_to_octal("-rwxrwxrwx").as_deref(), Some("777"));
        assert_eq!(perms_to_octal("----------").as_deref(), Some("000"));
        assert_eq!(perms_to_octal("lrwxr-xr-x").as_deref(), Some("755"));
    }

    #[test]
    fn test_perms_to_octal_special_bits() {
        // setuid + 755 -> 4755
        assert_eq!(perms_to_octal("-rwsr-xr-x").as_deref(), Some("4755"));
        // setuid without execute -> 4644
        assert_eq!(perms_to_octal("-rwSr--r--").as_deref(), Some("4644"));
        // setgid + 755 -> 2755
        assert_eq!(perms_to_octal("-rwxr-sr-x").as_deref(), Some("2755"));
        // sticky bit on /tmp-style dir -> 1777
        assert_eq!(perms_to_octal("drwxrwxrwt").as_deref(), Some("1777"));
        // setuid + setgid + sticky
        assert_eq!(perms_to_octal("-rwsrwsrwt").as_deref(), Some("7777"));
    }

    #[test]
    fn test_perms_to_octal_garbage() {
        assert_eq!(perms_to_octal(""), None);
        assert_eq!(perms_to_octal("short"), None);
    }

    #[test]
    fn test_compact_long_format_includes_octal() {
        let input = "total 48\n\
                     drwxr-xr-x  2 user  staff    64 Jan  1 12:00 src\n\
                     -rw-r--r--  1 user  staff  1234 Jan  1 12:00 Cargo.toml\n\
                     -rwxr-xr-x  1 user  staff   500 Jan  1 12:00 build.sh\n";
        let (entries, _parsed, _truncated, _hidden) = compact_ls(input, false, true);
        assert!(
            entries.contains("755  src/"),
            "dir should be prefixed with octal perms, got: {entries}"
        );
        assert!(
            entries.contains("644  Cargo.toml  1.2K"),
            "file should be prefixed with octal perms, got: {entries}"
        );
        assert!(
            entries.contains("755  build.sh  500B"),
            "executable should show 755, got: {entries}"
        );
    }

    #[test]
    fn test_compact_short_format_omits_octal() {
        // Without -l, no octal prefix even though we still parse `ls -la`
        // under the hood.
        let input = "total 48\n\
                     -rw-r--r--  1 user  staff  1234 Jan  1 12:00 Cargo.toml\n";
        let (entries, _parsed, _truncated, _hidden) = compact_ls(input, false, false);
        assert!(
            !entries.contains("644"),
            "short format must not include octal perms, got: {entries}"
        );
        assert!(entries.contains("Cargo.toml"));
    }

    #[test]
    fn test_compact_short_format_is_names_only() {
        let input = "total 48\n\
                     -rw-r--r--  1 user  staff  1234 Jan  1 12:00 Cargo.toml\n\
                     drwxr-xr-x  2 user  staff    64 Jan  1 12:00 src\n\
                     lrwxr-xr-x  1 user  staff    10 Jan  1 12:00 link -> target\n";
        let (entries, _parsed, _truncated, _hidden) = compact_ls(input, false, false);
        assert_eq!(entries, "src/\nCargo.toml\nlink -> target\n");
    }

    fn long_line(kind: char, name: &str) -> String {
        format!("{kind}rw-r--r--  1 user  staff  1234 Jan  1 12:00 {name}\n")
    }

    fn one_per_line(names: &[&str]) -> String {
        names.iter().map(|name| format!("{name}\n")).collect()
    }

    #[test]
    fn test_render_bare_ls_is_native_when_markers_cost_more() {
        let raw: String = ["src", "docs", "tests", "a.rs"]
            .iter()
            .map(|n| long_line(if n.contains('.') { '-' } else { 'd' }, n))
            .collect();
        let native = one_per_line(&["a.rs", "docs", "src", "tests"]);
        assert_eq!(render(&raw, Some(&native), false, false, 0), native);
    }

    #[test]
    fn test_render_bare_ls_is_native_when_the_hint_costs_more() {
        let raw = format!(
            "{}{}{}",
            long_line('-', "Cargo.toml"),
            long_line('d', "target"),
            long_line('-', "README.md")
        );
        let native = one_per_line(&["Cargo.toml", "README.md", "target"]);
        assert_eq!(render(&raw, Some(&native), false, false, 0), native);
    }

    #[test]
    fn test_render_bare_ls_keeps_compact_when_it_saves() {
        let files: Vec<String> = (0..CAP_INVENTORY + 40)
            .map(|i| format!("file_with_a_long_name_{i:03}.txt"))
            .collect();
        let mut raw: String = files.iter().map(|name| long_line('-', name)).collect();
        raw.push_str(&long_line('d', "node_modules"));
        let mut names: Vec<&str> = files.iter().map(String::as_str).collect();
        names.push("node_modules");
        let native = one_per_line(&names);
        let out = render(&raw, Some(&native), false, false, 0);
        assert!(out.starts_with("file_with_a_long_name_000.txt\n"), "{out}");
        assert!(out.contains("... (40 more, 1 filtered)"), "{out}");
        assert!(estimate_tokens(&out) < estimate_tokens(&native));
    }

    #[test]
    fn test_render_bare_ls_never_exceeds_native() {
        let names = [
            "a",
            "src",
            "node_modules",
            "target",
            ".git",
            "x.rs",
            "my file",
        ];
        for n in 0..=names.len() {
            for dirs_mask in 0..(1u32 << n) {
                let raw: String = names[..n]
                    .iter()
                    .enumerate()
                    .map(|(i, name)| {
                        long_line(if (dirs_mask >> i) & 1 == 1 { 'd' } else { '-' }, name)
                    })
                    .collect();
                let native = one_per_line(&names[..n]);
                let out = render(&raw, Some(&native), false, false, 0);
                assert!(
                    estimate_tokens(&out) <= estimate_tokens(&native),
                    "rtk ls emitted {out:?} for native {native:?}"
                );
            }
        }
    }

    #[test]
    fn test_render_unparsed_listing_is_held_to_native() {
        let raw = "Desktop:\ntotal 0\n\ngo:\ntotal 0\n";
        let native = "Desktop:\n\ngo:\n";
        assert_eq!(render(raw, Some(native), false, false, 0), native);
        assert_eq!(render(raw, None, false, false, 0), raw);
    }

    #[test]
    fn test_render_unrecognised_date_format_is_held_to_native() {
        let raw = "total 8\n\
                   -rw-r--r--  1 user  staff  1234 Oct 28 16:25:03 2026 Cargo.toml\n\
                   drwxr-xr-x  2 user  staff    64 Oct 28 16:25:03 2026 src\n";
        let native = "Cargo.toml\nsrc\n";
        assert_eq!(render(raw, Some(native), false, false, 0), native);
    }

    #[test]
    fn test_render_long_listing_keeps_compact_when_it_saves() {
        let raw = format!("{}{}", long_line('d', "src"), long_line('-', "a.rs"));
        let compact = "644  src/\n644  a.rs  1.2K\n";
        assert_eq!(render(&raw, Some(&raw), false, true, 0), compact);
        assert_eq!(render(&raw, None, false, true, 0), compact);
    }

    #[test]
    fn test_render_long_listing_is_held_to_native() {
        let raw = format!("{}{}", long_line('d', "src"), long_line('-', "a.rs"));
        let native = "a.rs\n";
        assert_eq!(render(&raw, Some(native), false, true, 0), native);
    }

    #[test]
    fn test_render_without_native_keeps_compact() {
        let raw = format!("{}{}", long_line('d', "src"), long_line('-', "a.rs"));
        assert_eq!(render(&raw, None, false, false, 0), "src/\na.rs\n");
    }

    #[test]
    fn test_render_empty_directory_matches_bare_ls() {
        let raw = "total 0\n\
                   drwxr-xr-x  2 user  staff  64 Jan  1 12:00 .\n\
                   drwxr-xr-x  2 user  staff  64 Jan  1 12:00 ..\n";
        assert_eq!(render(raw, Some(""), false, false, 0), "");
        assert_eq!(render(raw, None, false, true, 0), "(empty)\n");
    }

    #[test]
    fn test_compact_chinese_locale_fallback() {
        let input = "total 8\n\
                      drwxr-xr-x  2 user staff  64  1月  1 12:00 src\n\
                      -rw-r--r--  1 user staff 1234  1月  1 12:00 main.rs\n";
        let (entries, parsed_count, _truncated, _hidden) = compact_ls(input, false, false);
        assert_eq!(parsed_count, 0);
        assert!(entries.is_empty());
    }
}
