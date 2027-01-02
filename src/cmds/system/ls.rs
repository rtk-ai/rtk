//! Filters directory listings into a compact tree format.

use super::constants::NOISE_DIRS;
use crate::core::arg_tokenizer::{
    self, Abbreviation, Attachment, Dialect, Flag, Grammar, Token, TokenKind, ValueSpec,
};
use crate::core::args_utils;
use crate::core::guard::never_worse;
use crate::core::runner::{self, RunOptions};
use crate::core::shell::display_args;
use crate::core::tracking::estimate_tokens;
use crate::core::truncate::CAP_INVENTORY;
use crate::core::utils::{ChildArgExt, resolved_command};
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
const RECURSIVE: Flag = Flag::long("recursive");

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
    RECURSIVE,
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
    recursive: bool,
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
        recursive: tokens
            .iter()
            .any(|t| is_short_in(t, &['R']) || t.is(&RECURSIVE)),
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
        recursive,
        child_args,
    } = plan(args);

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
            (0, _) => render(raw, listed, show_all, show_long, !recursive, verbose),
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

fn render(
    raw: &str,
    native: Option<&str>,
    show_all: bool,
    show_long: bool,
    keep_sections: bool,
    verbose: u8,
) -> String {
    let (entries, parsed_count, truncated, filtered) =
        compact_ls(raw, show_all, show_long, keep_sections);

    // The parser returns no compact text if it saw entries but parsed none.
    // An actually empty listing yields a marker instead, subject to Never Worse.
    if parsed_count == 0 && entries.is_empty() {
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

/// Long-listing mode and link-count fields remain recognizable even when the
/// date parser cannot understand the locale or an explicit time format.
static LS_ROW_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[ \t]*(?:[0-9][^ \t]*[ \t]+)*([bcdlps?-][rwxstST-]{9}[.+@]?)\s+\d+\s").unwrap()
});

fn is_listing_header(line: &str, next: Option<&str>) -> bool {
    // Even a complete long row can be a directory name. Only a directory
    // section has a following total, indented under GNU --dired.
    line.ends_with(':')
        && (next.is_some_and(|l| l.trim_start().starts_with("total ")) || !LS_ROW_RE.is_match(line))
}

/// The section still has entries when a row cannot be parsed or is filtered.
/// Only an exact literal directory name, following the date metadata, is exempt.
fn is_section_dot_entry(line: &str) -> bool {
    line.starts_with('d')
        && LS_DATE_RE
            .find(line)
            .is_some_and(|date| matches!(&line[date.end()..], "." | ".."))
}

fn strip_numeric_row_prefix(line: &str) -> &str {
    if let Some(mode) = LS_ROW_RE.captures(line).and_then(|fields| fields.get(1)) {
        &line[mode.start()..]
    } else {
        line
    }
}

fn attributed_line(header: Option<&str>, line: &str) -> String {
    match header {
        Some(header) => format!("{header}\n{line}"),
        None => line.to_string(),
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
/// truncated holds compact entries beyond the CAP_INVENTORY display cap,
/// each prefixed with its directory header when present.
/// filtered holds excluded noise directory names and unparsable entries, with
/// directory attribution when present.
/// If parsed_count == 0 but raw had content, caller should fall back to raw output.
fn compact_ls(
    raw: &str,
    show_all: bool,
    show_long: bool,
    keep_sections: bool,
) -> (String, usize, Vec<String>, Vec<String>) {
    #[derive(Default)]
    struct ListingGroup {
        header: Option<String>,
        has_entries: bool,
        dirs: Vec<(String, Option<String>)>,
        files: Vec<(String, String, Option<String>)>,
    }
    let mut groups = vec![ListingGroup::default()];
    let mut lines_seen: usize = 0;
    let mut parsed_count: usize = 0;
    let mut dotdirs: usize = 0;
    let mut filtered: Vec<String> = Vec::new();

    // GNU --dired indents headers, totals and rows, and appends offsets.
    // Detect its footer before stripping indentation from a possible path.
    let dired = keep_sections
        && raw
            .lines()
            .next_back()
            .is_some_and(|line| line.starts_with("//DIRED-OPTIONS// "));
    let mut at_section_start = true;
    let mut lines = raw.lines().peekable();
    while let Some(raw_line) = lines.next() {
        if raw_line.is_empty() {
            at_section_start = true;
            continue;
        }
        let line = if dired {
            if ["//DIRED//", "//SUBDIRED//", "//DIRED-OPTIONS//"]
                .iter()
                .any(|prefix| raw_line.starts_with(prefix))
            {
                continue;
            }
            raw_line.strip_prefix("  ").unwrap_or(raw_line)
        } else {
            raw_line
        };
        if keep_sections && at_section_start && is_listing_header(line, lines.peek().copied()) {
            groups.push(ListingGroup {
                header: Some(line.to_string()),
                ..ListingGroup::default()
            });
            at_section_start = false;
            continue;
        }
        at_section_start = false;
        if line.starts_with("total ") {
            continue;
        }
        lines_seen += 1;
        let index = groups.len() - 1;
        let group = &mut groups[index];
        let named = group.header.is_some();
        let row = if keep_sections {
            strip_numeric_row_prefix(line)
        } else {
            line
        };
        let dot_entry = if named {
            is_section_dot_entry(row)
        } else {
            is_dotdir(row)
        };
        group.has_entries |= !dot_entry;

        let Some((file_type, perms, size, name)) = parse_ls_line(row) else {
            if dot_entry {
                dotdirs += 1;
            } else {
                filtered.push(attributed_line(group.header.as_deref(), line.trim()));
            }
            continue;
        };
        parsed_count += 1;

        // Filter noise dirs unless dotfiles were requested; every entry the
        // child printed and RTK drops is recorded so the hint can recover it.
        if !show_all && NOISE_DIRS.iter().any(|noise| name == *noise) {
            filtered.push(attributed_line(
                group.header.as_deref(),
                &format!("{}/", name),
            ));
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
            group.dirs.push((name, octal));
        } else {
            // Regular files, symlinks, character/block devices, pipes, sockets
            group.files.push((name, human_size(size), octal));
        }
    }

    if parsed_count == 0 && lines_seen > dotdirs {
        // Preserve the caller's lossless fallback for unrecognized listings.
        return (String::new(), 0, Vec::new(), Vec::new());
    }

    let mut entries = String::new();
    let mut truncated = Vec::new();
    let mut displayed = 0;
    for group in &groups {
        // Dirs first, then files — one compact line each
        let mut all_lines: Vec<String> = Vec::with_capacity(group.dirs.len() + group.files.len());
        for (name, octal) in &group.dirs {
            all_lines.push(match octal {
                Some(octal) => format!("{}  {}/", octal, name),
                None => format!("{}/", name),
            });
        }
        for (name, size, octal) in &group.files {
            all_lines.push(match (show_long, octal) {
                (false, _) => name.clone(),
                (true, Some(octal)) => format!("{}  {}  {}", octal, name, size),
                (true, None) => format!("{}  {}", name, size),
            });
        }

        if all_lines.is_empty()
            && (if group.header.is_some() {
                group.has_entries
            } else {
                groups.len() > 1
            })
        {
            continue;
        }
        if all_lines.is_empty() || displayed < CAP_INVENTORY {
            if !entries.is_empty() {
                entries.push('\n');
            }
            if let Some(header) = &group.header {
                entries.push_str(header);
                entries.push('\n');
            }
            if all_lines.is_empty() {
                entries.push_str("(empty)\n");
            }
        }
        for line in all_lines {
            if displayed < CAP_INVENTORY {
                entries.push_str(&line);
                entries.push('\n');
                displayed += 1;
            } else {
                // Recovery can begin mid-section: attribute each hidden entry.
                truncated.push(attributed_line(group.header.as_deref(), &line));
            }
        }
    }

    (entries, parsed_count, truncated, filtered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::arg_tokenizer::{TakesValueRow, assert_takes_value_table};

    fn compact_ls(raw: &str, all: bool, long: bool) -> (String, usize, Vec<String>, Vec<String>) {
        super::compact_ls(raw, all, long, true)
    }

    fn render(raw: &str, native: Option<&str>, all: bool, long: bool, verbose: u8) -> String {
        super::render(raw, native, all, long, true, verbose)
    }

    #[test]
    fn test_recursive_listing_uses_option_tokens_not_operands_or_values() {
        for args in [&["-lR", "d"][..], &["--recursive", "d"], &["--rec", "d"]] {
            assert!(plan_of(args).recursive, "{args:?}");
        }
        for args in [
            &["--", "-R"][..],
            &["--", "--recursive"],
            &["-I", "-R", "d"],
        ] {
            assert!(!plan_of(args).recursive, "{args:?}");
        }
        assert!(!plan_bsd(&["-D", "-R", "d"]).recursive);
    }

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
    fn gnu_row_shaped_operands_keep_their_sections() {
        let raw = include_str!("../../../tests/fixtures/ls/mixed.txt");
        let (entries, count, truncated, filtered) = compact_ls(raw, false, true);
        let mut expected = String::from("4755  s:  0B\n");
        for header in [
            "  2 4.0K -rw-r--r-- 1 user staff 0 Jan  1 12:00 name",
            "-rw-r--r--. 1 example",
            "123 -rw-r--r-- 1 example",
            "123 -rw-r--r-- 1x example",
            "?rw-r--r-- 1 example",
            "dir -rw-r--r-- 1 example",
        ] {
            expected.push_str(&format!("\n{header}:\n644  same:  0B\n"));
        }
        expected.push_str("\nempty:\n(empty)\n\nother:\n644  same:  0B\n");
        assert_eq!(entries, expected);
        assert_eq!(count, 8);
        assert!(truncated.is_empty() && filtered.is_empty());
        assert!(estimate_tokens(&entries) * 100 <= estimate_tokens(raw) * 80);
    }

    #[test]
    fn gnu_colon_operands_stay_loose_at_start_of_listing() {
        let modes = include_str!("../../../tests/fixtures/ls/modes.txt");
        let devices = include_str!("../../../tests/fixtures/ls/devices.txt");
        let human = include_str!("../../../tests/fixtures/ls/human.txt");
        let rows = modes
            .lines()
            .take(8)
            .chain(devices.lines().take(2))
            .chain(human.lines().take(2));
        for (row, expected) in rows.zip([
            "4644  S:",
            "1644  T:",
            "644  fifo:",
            "777  link: -> tgt:",
            "644  padded:",
            "4755  s:",
            "755  socket:",
            "1755  t:",
            "660  block:",
            "666  char:",
            "644  fifo:",
            "644  padded:",
        ]) {
            let raw = format!("{row}\n\nother:\ntotal 0\n{}", long_line('-', "same:"));
            let (visible, count, _, filtered) = compact_ls(&raw, false, true);
            let (loose, group) = visible.split_once("\n\n").expect(&visible);
            assert_eq!(loose.rsplit_once("  ").expect(loose).0, expected, "{row}");
            assert_eq!(group, "other:\n644  same:  1.2K\n");
            assert_eq!(count, 2);
            assert!(filtered.is_empty());
        }
    }

    #[test]
    fn gnu_symlink_fragments_do_not_start_sections() {
        let raw = include_str!("../../../tests/fixtures/ls/boundary.txt");
        let (visible, _, _, filtered) = compact_ls(raw, false, false);
        assert_eq!(visible, "bound:\nlink -> tgt\n\nother:\nsame:\n");
        assert_eq!(filtered, ["bound:\nfake:", "bound:\nnext:"]);
    }

    #[test]
    fn section_boundaries_require_a_separator_and_colon() {
        let raw = format!(
            "a:\nfake:\ntotal 0\n{}\nother;\n{}",
            long_line('-', "one"),
            long_line('-', "two")
        );
        let (visible, _, _, filtered) = compact_ls(&raw, false, false);
        assert_eq!(visible, "a:\none\ntwo\n");
        assert_eq!(filtered, ["a:\nfake:", "a:\nother;"]);
    }

    #[test]
    fn gnu_dot_directories_are_empty_but_filtered_lookalikes_are_not() {
        let raw = include_str!("../../../tests/fixtures/ls/dots.txt");
        let (visible, _, _, filtered) = compact_ls(raw, true, false);
        assert_eq!(
            visible,
            "alsoempty:\n(empty)\n\nempty:\n(empty)\n\nother:\nsame:\n"
        );
        assert_eq!(
            filtered,
            [format!(
                "dots:\n{}",
                raw.lines().find(|l| l.ends_with(" notes.")).expect("file")
            )]
        );

        let custom = include_str!("../../../tests/fixtures/ls/custom.txt");
        let (visible, _, _, filtered) = compact_ls(custom, false, false);
        assert_eq!(visible, "b:\nanchor\n\nempty:\n(empty)\n");
        let rows: Vec<_> = custom
            .lines()
            .filter(|l| l.ends_with('.'))
            .map(|l| format!("d:\n{l}"))
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(filtered, rows);

        let unknown = include_str!("../../../tests/fixtures/ls/unknown.txt");
        let (visible, _, _, filtered) = compact_ls(unknown, false, false);
        assert_eq!(visible, "b:\nanchor\n");
        assert_eq!(
            filtered.last().expect("unparsed directory"),
            &format!("unknown:\n{}", unknown.lines().next_back().expect("row"))
        );
    }

    #[test]
    fn gnu_filtered_only_sections_keep_recovery_and_unparsed_sections_fall_back() {
        let noise = include_str!("../../../tests/fixtures/ls/noise.txt");
        let (visible, count, _, filtered) = compact_ls(noise, false, true);
        assert_eq!(visible, "");
        assert_eq!(count, 2);
        assert_eq!(filtered, ["more:\nnode_modules/", "noise:\ntarget/"]);
        assert_eq!(
            render(noise, None, false, true, 0).lines().next(),
            Some("... (2 filtered)")
        );

        let raw = include_str!("../../../tests/fixtures/ls/fallback.txt");
        assert_eq!(render(raw, None, false, true, 0), raw);
        let native = "empty:\n\nonly:\nunparsed\n";
        assert_eq!(render(raw, Some(native), false, false, 0), native);
    }

    #[test]
    fn gnu_dired_strips_metadata_only_for_nonrecursive_sections() {
        let raw = include_str!("../../../tests/fixtures/ls/dired.txt");
        let (visible, count, _, filtered) = compact_ls(raw, false, false);
        assert_eq!(
            visible,
            "123 -rw-r--r-- 1 example:\nsame:\n\nempty:\n(empty)\n\nother:\nsame:\n"
        );
        assert_eq!(count, 2);
        assert!(filtered.is_empty());

        let recursive = include_str!("../../../tests/fixtures/ls/recursive-dired.txt");
        let (visible, count, _, filtered) = super::compact_ls(recursive, false, true, false);
        assert_eq!(
            visible,
            "755  sub/\n755  deep/\n644  top  0B\n644  leaf  0B\n644  end  0B\n"
        );
        assert_eq!(count, 5);
        assert_eq!(filtered.len(), 9);
        assert_eq!(
            &filtered[..6],
            [
                "rec:",
                "total 4",
                "rec/sub:",
                "total 4",
                "rec/sub/deep:",
                "total 0"
            ]
        );
        assert!(
            filtered
                .iter()
                .rev()
                .take(3)
                .map(String::as_str)
                .eq(recursive.lines().rev().take(3))
        );
    }

    #[test]
    fn gnu_dired_options_without_space_is_a_recoverable_symlink_fragment() {
        let raw = include_str!("../../../tests/fixtures/ls/fragment.txt");
        let (visible, _, _, filtered) = compact_ls(raw, false, false);
        assert_eq!(visible, "other:\nsame:\n\ntail:\nlink -> tgt\n");
        assert_eq!(filtered, ["tail:\n//DIRED-OPTIONS//fragment"]);
    }

    #[test]
    fn regression_review_prefixed_and_indented_rows_are_not_headers() {
        for (prefix, indent) in [("0 ", ""), ("12345 ", ""), ("", "  ")] {
            let mut raw = format!(
                "{indent}{prefix}-rw-r--r-- 1 me me 0 Jan  1 12:00 loose:\n\n\
                 {indent}d:\n{indent}total 4\n\
                 {indent}{prefix}prw-rw-r-- 1 me me 0 Jan  1 12:00 fifo:\n\
                 {indent}{prefix}-rw-r--r-- 1 me me 0 Jan  1 12:00 same:\n\
                 {indent}{prefix}drwxr-xr-x 2 me me 0 Jan  1 12:00 sub:\n\n\
                 {indent}b:\n{indent}total 4\n\
                 {indent}{prefix}-rw-r--r-- 1 me me 0 Jan  1 12:00 other:\n"
            );
            if !indent.is_empty() {
                raw.push_str(
                    "//DIRED// 31 37\n//SUBDIRED// 40 41\n//DIRED-OPTIONS// --quoting-style=literal\n",
                );
            }
            let (visible, count, truncated, filtered) = compact_ls(&raw, true, true);
            let (loose, groups) = visible.split_once("\nd:\n").expect(&visible);
            let (d, b) = groups.split_once("\nb:\n").expect(&visible);
            assert!(loose.contains("loose:  0B"), "{visible}");
            assert!(d.contains("755  sub:/"), "{visible}");
            assert!(
                d.contains("fifo:  0B") && d.contains("same:  0B"),
                "{visible}"
            );
            assert!(b.contains("other:  0B"), "{visible}");
            assert!(!visible.contains("(empty)"), "{visible}");
            assert_eq!(count, 5);
            assert!(truncated.is_empty() && filtered.is_empty());
        }
    }

    #[test]
    fn regression_review_colon_rows_in_synthetic_long_formats() {
        let raw = "d:\ntotal 0\n\
                   -rw-rw-r--+ 1 me me 0 Jan  1 12:00 acl:\n\
                   -rw-r--r--@ 1 me me 0 Jan  1 12:00 x:\n\
                   -rw-r--r--. 1 me me 0 Jan  1 12:00 selinux:\n\
                   2kB -rw-r--r-- 1 me me 0 Jan  1 12:00 kilo:\n\
                   prw-rw-r-- 1 me me 0 Jan  1 12:00 fifo:\n\
                   lrwxrwxrwx 1 me me 4 Jan  1 12:00 link -> tgt:\n\n\
                   b:\ntotal 0\n";
        // The same shapes can appear before the first header as loose operands.
        for row in raw.lines().skip(2).take(6) {
            assert!(!is_listing_header(row, None), "{row}");
        }
        let (visible, count, _, _) = compact_ls(raw, true, true);
        assert_eq!(count, 6);
        assert_eq!(
            visible,
            "d:\n664  acl:  0B\n644  x:  0B\n644  selinux:  0B\n644  kilo:  0B\n664  fifo:  0B\n777  link -> tgt:  4B\n\nb:\n(empty)\n"
        );
    }

    #[test]
    fn regression_review_real_rows_do_not_make_an_empty_group() {
        for row in [
            "-rw-r--r-- 1 me me 0 Jan  1 12:00 notes.",
            "-rw-r--r-- 1 me me 0 Jan  1 10000 future",
            "drwxr-xr-x 2 me me 0 Jan  1 12:00 node_modules",
        ] {
            let raw = format!(
                "a:\ntotal 0\n{row}\n\nb:\ntotal 0\n{}\nempty:\ntotal 0\n",
                long_line('-', "ordinary")
            );
            let (visible, _, _, filtered) = compact_ls(&raw, false, true);
            assert!(!visible.contains("a:\n(empty)"), "{visible}");
            assert!(visible.contains("b:\n644  ordinary"), "{visible}");
            assert!(visible.ends_with("empty:\n(empty)\n"), "{visible}");
            if row.ends_with("future") {
                assert_eq!(filtered, [format!("a:\n{row}")]);
            }
        }
    }

    #[test]
    fn regression_review_header_is_hidden_when_all_its_entries_are_capped() {
        let mut raw = String::from("big:\ntotal 0\n");
        for n in 0..120 {
            raw.push_str(&long_line('-', &format!("file-{n:03}")));
        }
        raw.push_str("\ncolon:\ntotal 0\n");
        raw.push_str(&long_line('-', "one:"));
        raw.push_str(&long_line('-', "two:"));
        let (visible, count, truncated, filtered) = compact_ls(&raw, false, true);
        assert_eq!(count, 122);
        assert!(!visible.lines().any(|line| line == "colon:"), "{visible}");
        assert_eq!(truncated.len(), count - CAP_INVENTORY);
        let hidden_colon: Vec<_> = truncated
            .iter()
            .filter(|line| line.starts_with("colon:\n"))
            .map(String::as_str)
            .collect();
        assert_eq!(
            hidden_colon,
            ["colon:\n644  one:  1.2K", "colon:\n644  two:  1.2K"]
        );
        assert!(filtered.is_empty());
    }

    #[test]
    fn test_grouped_captured_gnu_listing() {
        // Captured with LC_ALL=C ls -l 'first dir' second (duplicate colon names).
        let raw = "first dir:\ntotal 4\n-rw------- 1 hermesworker hermesworker 7 Oct 31 21:56 same:\n\nsecond:\ntotal 4\n-rw------- 1 hermesworker hermesworker 7 Oct 31 21:56 same:\n";
        let native = "first dir:\nsame:\n\nsecond:\nsame:\n";
        assert_eq!(render(raw, Some(native), false, false, 0), native);
        assert_eq!(render(raw, None, false, false, 0), native);
        assert_eq!(
            render(raw, Some(raw), false, true, 0),
            "first dir:\n600  same:  7B\n\nsecond:\n600  same:  7B\n"
        );
    }

    #[test]
    fn regression_grouped_populated_and_mixed_modes() {
        let raw = format!(
            "{}\nfirst dir:\ntotal 4\n{}\nsecond:\ntotal 4\n{}",
            long_line('-', "loose:"),
            long_line('-', "same:"),
            long_line('-', "same:")
        );
        let native = "loose:\n\nfirst dir:\nsame:\n\nsecond:\nsame:\n";
        for long in [false, true] {
            let expected = if long {
                "644  loose:  1.2K\n\nfirst dir:\n644  same:  1.2K\n\nsecond:\n644  same:  1.2K\n"
            } else {
                native
            };
            let (entries, parsed, truncated, filtered) = compact_ls(&raw, false, long);
            assert_eq!(entries, expected);
            assert_eq!(parsed, 3);
            assert!(truncated.is_empty());
            assert!(filtered.is_empty());
            assert_eq!(render(&raw, None, false, long, 0), expected);
            let budget = if long { raw.as_str() } else { native };
            assert_eq!(render(&raw, Some(budget), false, long, 0), expected);
            assert!(estimate_tokens(expected) * 100 < estimate_tokens(&raw) * 80);
        }
    }

    #[test]
    fn regression_grouped_empty_directory_labels() {
        let raw = "total samples:\ntotal 0\n\nparent/child:\ntotal 0\n";
        let expected = "total samples:\n(empty)\n\nparent/child:\n(empty)\n";
        let native = "total samples:\n\nparent/child:\n";
        for long in [false, true] {
            let (entries, parsed, truncated, filtered) = compact_ls(raw, false, long);
            assert_eq!(entries, expected);
            assert_eq!(parsed, 0);
            assert!(truncated.is_empty());
            assert!(filtered.is_empty());
            assert_eq!(render(raw, None, false, long, 0), expected);
            assert_eq!(render(raw, Some(native), false, long, 0), native);
        }
    }

    #[test]
    fn regression_date_shaped_empty_directory_header() {
        // Captured from LC_ALL=C /bin/ls -l -- 'a b c d Jan 1 12:00 folder' other.
        let raw = "a b c d Jan 1 12:00 folder:\ntotal 0\n\nother:\ntotal 0\n";
        let native = "a b c d Jan 1 12:00 folder:\n\nother:\n";
        let expected = "a b c d Jan 1 12:00 folder:\n(empty)\n\nother:\n(empty)\n";
        for long in [false, true] {
            assert!(is_listing_header("a b c d Jan 1 12:00 folder:", None));
            let (entries, parsed, truncated, filtered) = compact_ls(raw, false, long);
            assert_eq!(entries, expected);
            assert_eq!(parsed, 0);
            assert!(truncated.is_empty());
            assert!(filtered.is_empty());
            assert_eq!(render(raw, None, false, long, 0), expected);
            let budget = if long { raw } else { native };
            assert_eq!(
                render(raw, Some(budget), false, long, 0),
                if long { expected } else { native }
            );
        }
    }

    #[test]
    fn regression_grouped_hidden_and_global_cap() {
        let mut raw = String::from("first dir:\ntotal 4\n");
        for i in 0..=CAP_INVENTORY {
            raw.push_str(&long_line('-', &format!("file{i:03}")));
        }
        raw.push_str(&format!(
            "{}\nsecond:\ntotal 4\n{}{}foreign row\n\nempty:\ntotal 0\n",
            long_line('d', "target"),
            long_line('-', "same"),
            long_line('d', "target")
        ));
        for long in [false, true] {
            let (entries, parsed, truncated, filtered) = compact_ls(&raw, false, long);
            assert_eq!(parsed, CAP_INVENTORY + 4);
            assert_eq!(
                entries
                    .lines()
                    .filter(|l| l.starts_with("file") || l.starts_with("644  file"))
                    .count(),
                CAP_INVENTORY
            );
            assert!(entries.starts_with("first dir:\n"));
            assert!(entries.ends_with("empty:\n(empty)\n"));
            assert_eq!(truncated.len(), 2);
            assert!(truncated[0].starts_with("first dir:\n"));
            assert!(truncated[1].starts_with("second:\n"));
            assert_eq!(
                filtered,
                [
                    "first dir:\ntarget/",
                    "second:\ntarget/",
                    "second:\nforeign row"
                ]
            );
            assert!(render(&raw, None, false, long, 0).contains("... (2 more, 3 filtered)"));
        }
    }

    #[test]
    fn regression_foreign_date_colon_row_retains_fallback() {
        for row in [
            "-rw-r--r-- 1 user staff 7 1月 1 12:00 file:",
            "-rw-r--r-- 1 user staff 7 Oct 28 16:25:03 2026 file:",
        ] {
            let raw = format!("dir with spaces:\ntotal 4\n{row}\n");
            for long in [false, true] {
                assert_eq!(render(&raw, None, false, long, 0), raw);
                let (_, parsed, _, _) = compact_ls(&raw, false, long);
                assert_eq!(parsed, 0);
                let mixed = format!("{raw}{}", long_line('-', "known"));
                let (_, parsed, _, filtered) = compact_ls(&mixed, false, long);
                assert_eq!(parsed, 1);
                assert_eq!(filtered, [format!("dir with spaces:\n{row}")]);
            }
        }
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
        assert_eq!(
            render(raw, None, false, false, 0),
            "Desktop:\n(empty)\n\ngo:\n(empty)\n"
        );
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
