//! Filters `ast-grep run` plain-mode output by grouping matches by file and
//! capping how many are shown. `--json` is left near-passthrough (explicit
//! structured-output request — see Correctness vs Token Savings), and so is
//! every subcommand other than `run`.

use crate::core::arg_tokenizer::{Dialect, Flag, Grammar, ValueSpec};
use crate::core::guard::never_worse;
use crate::core::shell::{display_args, with_args};
use crate::core::stream::exec_capture;
use crate::core::tracking;
use crate::core::utils::resolved_command;
use crate::core::{arg_tokenizer, truncate};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::ffi::OsString;
use std::sync::LazyLock;

/// Matches the `path:line:` prefix ast-grep emits for every match/context line.
/// A Windows drive prefix (`C:\` or `C:/`) is allowed ahead of the path; the
/// separator is required so a one-letter relative file such as `a:12:34` still
/// reads as line 12 of `a`.
static MATCH_LINE_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^(?P<file>(?:[A-Za-z]:[\\/])?[^:]+):(?P<line>\d+):(?P<content>.*)$")
        .unwrap()
});

const DEFAULT_MAX_TOTAL: usize = truncate::CAP_INVENTORY;
const DEFAULT_MAX_PER_FILE: usize = 5;

/// Recovery slug for the match lines the caps hold back.
const TEE_SLUG: &str = "ast-grep";

/// Bytes the compaction must save before it is worth storing the output to point at. Writing
/// the store is what produces the path the hint names, so the hint -- a few dozen bytes for a
/// store under the default directory -- cannot be measured before the decision that would
/// create it; the margin is required to clear this reserve instead. A `tee_directory` long
/// enough to outgrow it is the one case left that can strand an archive nothing points at.
const HINT_RESERVE: usize = 256;

/// Every subcommand `ast-grep --help` lists except `run` (read from ast-grep 0.45.3). Only
/// `run`'s plain output has the `path:line:content` shape this module parses: `scan` reports
/// diagnostics, whose `--report-style short` form parses well enough to be capped as if it
/// were a match list; `test` reports rule results; `outline` reports symbols; `help` and
/// `completions` print text meant to be read verbatim; and `lsp` speaks a protocol over stdin,
/// which capturing closes.
///
/// A subcommand ast-grep adds that this list lacks is filtered like a `run`: it runs with a
/// closed stdin and no live output, and is capped when every line of its output parses as
/// `path:line:content`. An entry ast-grep has since dropped costs only compression, on the
/// patterns and paths spelled like it.
const OTHER_SUBCOMMANDS: &[&str] = &[
    "scan",
    "test",
    "new",
    "lsp",
    "outline",
    "completions",
    "help",
];

/// `--flag=v` or `--flag v`.
const VALUE: ValueSpec = ValueSpec::value();

/// The value-taking options ast-grep accepts *ahead of* a subcommand. `ast-grep --help`
/// (0.45.3) lists three global options -- `-c/--config`, `-h/--help`, `-V/--version` -- and
/// only the first takes a value; every other option, `--color` among them, belongs to a
/// subcommand and is rejected before one. An entry missing here puts an option's value where
/// the subcommand is looked for, and a value reading as `run` (`-c run lsp`) hands an editor a
/// closed stdin.
const GLOBAL_FLAGS: &[Flag] = &[Flag::pair("c", "config").takes(VALUE)];

/// ast-grep's grammar before a subcommand.
const GLOBAL_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[GLOBAL_FLAGS]);

/// `run`'s own options, consulted only once the invocation is known to be a `run`: every
/// value-taking one ast-grep 0.45.3's `run --help` lists, and the ones RTK checks for. Being
/// wrong here costs compression, never correctness: the worst a value-taking entry missing from
/// this table does is leave a pattern looking like a free positional.
const RUN_FLAGS: &[Flag] = &[
    Flag::pair("A", "after").takes(VALUE),
    Flag::pair("B", "before").takes(VALUE),
    Flag::long("color").takes(VALUE),
    Flag::pair("C", "context").takes(VALUE),
    // `--debug-query[=<format>]`: the next argument stays a path.
    Flag::long("debug-query").takes(ValueSpec::attached_only()),
    Flag::long("globs").takes(VALUE),
    Flag::long("heading").takes(VALUE),
    Flag::long("inspect").takes(VALUE),
    INTERACTIVE,
    JSON,
    Flag::pair("k", "kind").takes(VALUE),
    Flag::pair("l", "lang").takes(VALUE),
    Flag::long("no-ignore").takes(VALUE),
    Flag::pair("p", "pattern").takes(VALUE),
    Flag::pair("r", "rewrite").takes(VALUE),
    Flag::long("selector").takes(VALUE),
    STDIN,
    Flag::long("strictness").takes(VALUE),
    Flag::pair("j", "threads").takes(VALUE),
];

/// `--stdin`: the source comes from the pipe.
const STDIN: Flag = Flag::long("stdin");

/// `-i`/`--interactive`: a full-screen session -- one prompt per match with a rewrite, a match
/// browser without one -- written to stdout while the answers are read from /dev/tty.
const INTERACTIVE: Flag = Flag::pair("i", "interactive");

/// `--json[=<STYLE>]`. ast-grep 0.45.3's `run --help`: "the json flag must use `=` to specify its
/// value".
const JSON: Flag = Flag::long("json").takes(ValueSpec::attached_only());

/// `run`'s grammar: the global options, which stay valid after `run`, and its own.
const RUN_GRAMMAR: Grammar = Grammar::new(Dialect::Posix, &[GLOBAL_FLAGS, RUN_FLAGS]);

/// Whether this invocation is one whose output the filter understands.
///
/// Read in two passes, because which options take a value depends on the subcommand that has
/// not been identified yet. The first pass knows only the options that may precede a
/// subcommand, so the first free positional it finds is the subcommand whenever the line names
/// one. Once that positional is `run`, the rest of the line is `run`'s own grammar and a second
/// pass reads it: without that, `run -p scan src/` took its pattern for the `scan` subcommand
/// and gave up the filter entirely.
///
/// A line ast-grep itself runs as `run` (see [`ast_grep_inserts_run`]) is identified too.
/// Short of either, the line is not identified -- an option this module does not know may have
/// claimed the real subcommand's place -- and any of the other names then disqualifies it,
/// wherever it sits among the free positionals before `--`. That costs a pattern or a path
/// spelled like a subcommand, which is compression; reading `lsp` as a `run` hands an editor a
/// closed stdin, which is correctness, and RTK's priority order picks correctness.
fn filters_this_invocation(args: &[String]) -> bool {
    let global_tokens = arg_tokenizer::tokenize_grammar(args, &GLOBAL_GRAMMAR);
    let positionals: Vec<&str> = arg_tokenizer::before_dashdash(&global_tokens)
        .iter()
        .filter(|t| t.is_free_positional())
        .map(|t| t.text)
        .collect();

    let identified_as_run = positionals.first() == Some(&"run") || ast_grep_inserts_run(args);
    if !identified_as_run && positionals.iter().any(|n| OTHER_SUBCOMMANDS.contains(n)) {
        return false;
    }

    // Two runs have to reach the terminal as they happen. `--stdin` reads the source from the
    // pipe that capturing closes. `-i` drives a full-screen session -- one prompt per match
    // with a rewrite, a match browser without one -- that it writes to stdout while reading
    // the answers from /dev/tty: capture swallows the whole session, prompt included, and
    // ast-grep goes on waiting for an answer to a question nothing has displayed.
    let run_tokens = arg_tokenizer::tokenize_grammar(args, &RUN_GRAMMAR);
    !arg_tokenizer::before_dashdash(&run_tokens)
        .iter()
        .any(|t| matches!(t.flag(), Some(&INTERACTIVE | &STDIN)))
}

/// Whether ast-grep puts `run` in front of the line before parsing it, so that nothing on it
/// is a subcommand: its first argument is an option and some argument names `--pattern` or
/// `--kind` (`insert_default_run` in ast-grep's `crates/cli/src/lib.rs`, the same rule in
/// 0.45.3 and 0.51.3). This reads raw argv, not tokens, because ast-grep does: a token reading
/// would disagree with the tool about the line it dispatches.
fn ast_grep_inserts_run(args: &[String]) -> bool {
    // ast-grep's `is_command`: a name before any `=`, `--` and the whole name or `-` and its
    // first letter.
    let names = |arg: &str, long: &str| {
        let arg = arg.split('=').next().unwrap_or(arg);
        if arg.starts_with("--") {
            arg.trim_start_matches("--") == long
        } else if arg.starts_with('-') {
            arg.trim_start_matches('-') == &long[..1]
        } else {
            false
        }
    };
    args.first().is_some_and(|first| first.starts_with('-'))
        && args
            .iter()
            .any(|arg| names(arg, "pattern") || names(arg, "kind"))
}

/// Whether the user asked for JSON, which passes through as an explicit structured-output
/// request. Read from tokens, not raw argv: past `--` a `--json` is a path, and every other
/// argument check in this module already respects that boundary.
fn requests_json(args: &[String]) -> bool {
    let tokens = arg_tokenizer::tokenize_grammar(args, &RUN_GRAMMAR);
    arg_tokenizer::before_dashdash(&tokens)
        .iter()
        .any(|t| t.is(&JSON))
}

/// Counts non-blank lines that are not `path:line:content`.
///
/// Plain `ast-grep run` output is made up entirely of that shape. Other modes
/// are not: in an `ast-grep scan` diagnostic only the `  ┌─ a.rs:2:13` locator
/// parses, while the rule id, severity, message and source line do not, and
/// `--heading` mode and POSIX paths containing a colon fail to parse the same
/// way. Grouping such a shape would keep whichever lines happen to parse and
/// discard the rest, so any non-zero count leaves the output alone. `search.rs::unparsed_signal` guards
/// grep/rg with the same rule.
fn unparsed_signal(raw: &str) -> usize {
    raw.lines()
        .filter(|line| !line.trim().is_empty() && !MATCH_LINE_RE.is_match(line))
        .count()
}

/// What [`filter_ast_grep`] produced: the text to print, and how many match lines the caps
/// held back. The count drives the recovery hint, which only [`run`] can emit because storing
/// the full output is I/O.
struct Filtered {
    text: String,
    hidden_lines: usize,
}

/// Groups raw `ast-grep run` plain output by file, keeping at most
/// `max_per_file` lines per file and `max_total` lines overall. Every line the
/// caps hold back is counted in a hint, so nothing disappears silently; any
/// other output shape is returned unchanged.
fn filter_ast_grep(raw: &str, max_per_file: usize, max_total: usize) -> Filtered {
    if unparsed_signal(raw) > 0 {
        return Filtered {
            text: raw.to_string(),
            hidden_lines: 0,
        };
    }

    let mut by_file: HashMap<&str, Vec<(usize, &str)>> = HashMap::new();
    let mut order: Vec<&str> = Vec::new();

    for line in raw.lines() {
        let Some(caps) = MATCH_LINE_RE.captures(line) else {
            continue;
        };
        let file = caps.name("file").unwrap().as_str();
        let line_num: usize = caps.name("line").unwrap().as_str().parse().unwrap_or(0);
        let content = caps.name("content").unwrap().as_str();
        if !by_file.contains_key(file) {
            order.push(file);
        }
        by_file.entry(file).or_default().push((line_num, content));
    }

    if order.is_empty() {
        return Filtered {
            text: raw.to_string(),
            hidden_lines: 0,
        };
    }

    let mut out = String::new();
    let mut shown_total = 0;
    let mut skipped_files = 0;
    let mut skipped_lines = 0;
    let mut hidden_lines = 0;

    for file in &order {
        let entries = &by_file[file];
        if shown_total >= max_total {
            skipped_files += 1;
            skipped_lines += entries.len();
            hidden_lines += entries.len();
            continue;
        }
        let mut shown_here = 0;
        for (line_num, content) in entries.iter().take(max_per_file) {
            if shown_total >= max_total {
                break;
            }
            out.push_str(file);
            out.push(':');
            out.push_str(&line_num.to_string());
            out.push(':');
            out.push_str(content);
            out.push('\n');
            shown_total += 1;
            shown_here += 1;
        }
        // `shown_here`, not `max_per_file`: `max_total` can cut a file short of
        // its own cap, and the hint has to cover every line this loop skipped.
        // ast-grep prints one line per matched source line and a structural
        // match spans several, so the unit is lines rather than matches.
        if entries.len() > shown_here {
            hidden_lines += entries.len() - shown_here;
            out.push_str(&format!(
                "  … {} more match line(s) in {}\n",
                entries.len() - shown_here,
                file
            ));
        }
    }

    // Lines, not just files: a file the total cap skips outright carries match lines too, and
    // counting only the files left them out of every tally the output carried -- 255 of 387
    // lines on the module's own fixture, with nothing saying they existed.
    if skipped_files > 0 {
        out.push_str(&format!(
            "… {} more match line(s) in {} more file(s) not shown\n",
            skipped_lines, skipped_files
        ));
    }

    Filtered {
        text: out,
        hidden_lines,
    }
}

pub fn run(args: &[String]) -> Result<i32> {
    // Capturing hands the child a closed stdin, so an invocation that reads one has to be
    // streamed instead -- `ast-grep lsp` otherwise served an editor an empty document.
    if !filters_this_invocation(args) {
        let forwarded: Vec<OsString> = args.iter().map(OsString::from).collect();
        return crate::core::runner::run_passthrough("ast-grep", &forwarded, 0);
    }

    let timer = tracking::TimedExecution::start();
    let real_cmd = with_args("ast-grep", &display_args(args));

    let is_json = requests_json(args);

    let mut cmd = resolved_command("ast-grep");
    cmd.args(args);
    let result = exec_capture(&mut cmd).context("Failed to execute ast-grep")?;

    let filtered_owned;
    let filtered: &str = if is_json {
        &result.stdout
    } else {
        let mut out = filter_ast_grep(&result.stdout, DEFAULT_MAX_PER_FILE, DEFAULT_MAX_TOTAL);
        // A count of what was cut is not a way to read it, so the whole output is stored and
        // pointed at, as every other capping filter does.
        if out.hidden_lines > 0 {
            let fallback = "  (use --json, narrow the pattern, or rtk proxy ast-grep)\n";
            // The guard below prints the raw output whenever the compacted form comes out
            // larger, and a search landing in that band would leave the archive written,
            // unreferenced, and one rotation slot poorer. Hence the margin check.
            let margin = result.stdout.len().saturating_sub(out.text.len());
            match (margin > HINT_RESERVE)
                .then(|| crate::core::tee::force_tee_hint(&result.stdout, TEE_SLUG))
                .flatten()
            {
                Some(hint) => {
                    out.text.push_str(&hint);
                    out.text.push('\n');
                }
                // Recovery is off, its directory is unwritable, or the compaction did not save
                // enough to pay for a hint. Name what still works rather than leave a count
                // with no route behind it.
                None => out.text.push_str(fallback),
            }
        }
        filtered_owned = out.text;
        &filtered_owned
    };

    let shown = never_worse(&result.stdout, filtered);
    timer.track(&real_cmd, "rtk ast-grep", &result.stdout, shown);
    print!("{}", shown);

    if !result.stderr.is_empty() {
        eprint!("{}", result.stderr);
    }

    Ok(result.exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::arg_tokenizer::{TokenKind, assert_takes_value_table};

    fn count_tokens(s: &str) -> usize {
        s.split_whitespace().count()
    }

    fn filtered(raw: &str, max_per_file: usize, max_total: usize) -> String {
        filter_ast_grep(raw, max_per_file, max_total).text
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn test_groups_and_caps_by_file() {
        let input = "\
src/a.rs:1:fn foo() {}
src/a.rs:2:fn bar() {}
src/a.rs:3:fn baz() {}
src/b.rs:10:fn qux() {}
";
        let out = filtered(input, 2, 50);
        assert!(out.contains("src/a.rs:1:"));
        assert!(out.contains("src/a.rs:2:"));
        assert!(!out.contains("src/a.rs:3:"));
        assert!(out.contains("1 more match line(s) in src/a.rs"));
        assert!(out.contains("src/b.rs:10:"));
    }

    #[test]
    fn test_empty_input() {
        assert_eq!(filtered("", 5, 50), "");
    }

    #[test]
    fn test_unparseable_input_falls_back_unchanged() {
        let input = "no colons here\njust plain text\n";
        assert_eq!(filtered(input, 5, 50), input);
    }

    /// ast-grep echoes absolute path arguments verbatim, so on Windows every
    /// line starts with a drive letter whose colon `[^:]+` cannot cross.
    #[test]
    fn test_windows_drive_letter_paths_are_grouped() {
        let input = "\
C:\\src\\a.rs:1:static A: X = foo();
C:\\src\\a.rs:2:static B: X = foo();
C:\\src\\a.rs:3:static C: X = foo();
D:/work/b.rs:10:static D: X = foo();
";
        let out = filtered(input, 2, 50);
        assert!(
            out.contains("C:\\src\\a.rs:1:static A: X = foo();"),
            "{out}"
        );
        assert!(!out.contains("C:\\src\\a.rs:3:"), "{out}");
        assert!(
            out.contains("1 more match line(s) in C:\\src\\a.rs"),
            "{out}"
        );
        assert!(out.contains("D:/work/b.rs:10:static D"), "{out}");
    }

    /// A one-letter relative file is not a drive: `a:12:34` is line 12 of `a`.
    #[test]
    fn test_single_letter_file_is_not_a_drive() {
        let caps = MATCH_LINE_RE.captures("a:12:34 + x").expect("parses");
        assert_eq!(&caps["file"], "a");
        assert_eq!(&caps["line"], "12");
        assert_eq!(&caps["content"], "34 + x");
    }

    /// A scan diagnostic parses only on its locator line, so grouping it would
    /// keep `  ┌─ a.rs:2:13` and discard the rule id, severity, message and
    /// source line.
    #[test]
    fn test_scan_diagnostic_shape_passes_through() {
        let input = "\
warning[no-unwrap]: avoid unwrap
  ┌─ a.rs:2:13
  │
2 │     let x = foo().unwrap();
  │             ^^^^^^^^^^^^^^
";
        assert_eq!(filtered(input, 5, 50), input);
    }

    /// `max_total` can cut a file short before its own `max_per_file` cap is
    /// reached; the per-file hint must still account for the remainder.
    #[test]
    fn test_total_cap_hints_lines_it_cut() {
        let input = "\
a.rs:1:one
a.rs:2:two
a.rs:3:three
a.rs:4:four
a.rs:5:five
b.rs:1:six
b.rs:2:seven
b.rs:3:eight
";
        let out = filtered(input, 5, 6);
        assert!(out.contains("b.rs:1:six"), "{out}");
        assert!(!out.contains("b.rs:2:seven"), "{out}");
        assert!(
            out.contains("2 more match line(s) in b.rs"),
            "cut lines must be hinted, got: {out}"
        );
    }

    /// A file the total cap skips outright carries match lines too. Reporting only how many
    /// FILES were dropped left those lines out of every tally the output carried.
    #[test]
    fn test_skipped_files_have_their_lines_counted() {
        let mut input = String::new();
        for file in 'a'..='d' {
            for line in 1..=10 {
                input.push_str(&format!("{file}.rs:{line}:match\n"));
            }
        }
        let out = filter_ast_grep(&input, 5, 10);

        // Two files shown (5 lines each), two skipped entirely: 5 held back per shown file
        // and 10 per skipped one.
        assert!(
            out.text
                .contains("20 more match line(s) in 2 more file(s) not shown"),
            "{}",
            out.text
        );
        assert_eq!(out.hidden_lines, 30, "{}", out.text);

        // Every one of the 40 lines is either printed or counted.
        let shown = out
            .text
            .lines()
            .filter(|l| MATCH_LINE_RE.is_match(l))
            .count();
        assert_eq!(shown + out.hidden_lines, 40);
    }

    #[test]
    fn test_capped_output_always_carries_a_route_to_the_rest() {
        // The count is not the recovery. Whether or not the tee is available, the output has
        // to name something the reader can actually run.
        let mut input = String::new();
        for file in 'a'..='d' {
            for line in 1..=10 {
                input.push_str(&format!("{file}.rs:{line}:match\n"));
            }
        }
        let out = filter_ast_grep(&input, 5, 10);
        assert!(out.hidden_lines > 0);
        // The trailer states the size of what is missing; `run` then appends the route.
        assert!(
            out.text.contains("not shown"),
            "a count of the cut lines: {}",
            out.text
        );
    }

    #[test]
    fn test_nothing_held_back_reports_no_hidden_lines() {
        let input = "a.rs:1:one\nb.rs:2:two\n";
        assert_eq!(filter_ast_grep(input, 5, 50).hidden_lines, 0);
        assert_eq!(filter_ast_grep("", 5, 50).hidden_lines, 0);
        assert_eq!(filter_ast_grep("not parseable\n", 5, 50).hidden_lines, 0);
    }

    /// Once the line names `run`, a positional spelled like another subcommand is that run's
    /// pattern or its path. That is what the `run` short-circuit ahead of the
    /// `OTHER_SUBCOMMANDS` scan buys, and dropping the short-circuit fails here and nowhere
    /// else -- the arity of the options themselves is pinned by the two tests below.
    #[test]
    fn test_a_run_flag_value_is_not_read_as_a_subcommand() {
        for pattern in OTHER_SUBCOMMANDS {
            assert!(
                filters_this_invocation(&args(&["run", "-p", pattern, "src/"])),
                "-p {pattern}"
            );
            assert!(
                filters_this_invocation(&args(&["run", "--pattern", pattern])),
                "--pattern {pattern}"
            );
        }
        assert!(filters_this_invocation(&args(&[
            "run", "--globs", "outline", "-p", "$A"
        ])));
    }

    /// Arity, probed with the token whose presence flips the routing: an option missing from
    /// `run`'s table stops consuming the argument after it, which leaves a `--stdin` there
    /// standing as a flag and turns a search into a passthrough. Every entry is pinned that
    /// way, so dropping one fails here rather than quietly costing compression.
    #[test]
    fn test_a_run_option_value_is_not_read_as_a_flag() {
        for opt in [
            "-p",
            "-k",
            "-r",
            "-l",
            "-j",
            "-A",
            "-B",
            "-C",
            "--pattern",
            "--selector",
            "--strictness",
            "--kind",
            "--rewrite",
            "--lang",
            "--no-ignore",
            "--globs",
            "--threads",
            "--color",
            "--inspect",
            "--after",
            "--before",
            "--context",
            "--heading",
        ] {
            assert!(
                filters_this_invocation(&args(&["run", opt, "--stdin", "-p", "$A"])),
                "{opt}"
            );
        }
    }

    /// The other direction of the same table: an option that takes no separate value must not
    /// acquire one here, or it swallows the `--stdin` behind it and a run reading from the
    /// pipe gets captured. Two kinds qualify -- the flags ast-grep gives no value at all, and
    /// `--json`/`--debug-query`, which take one only when it is attached with `=`.
    #[test]
    fn test_a_valueless_run_flag_does_not_swallow_the_next_argument() {
        for flag in [
            "--follow",
            "-U",
            "--update-all",
            "--files-with-matches",
            "--json",
            "--debug-query",
        ] {
            assert!(
                !filters_this_invocation(&args(&["run", flag, "--stdin", "-p", "$A"])),
                "{flag}"
            );
        }
    }

    /// An interactive run writes its prompts to stdout but reads the answers from /dev/tty,
    /// so capture leaves it waiting on a terminal that has been shown nothing.
    #[test]
    fn test_an_interactive_run_is_not_captured() {
        assert!(!filters_this_invocation(&args(&[
            "run", "-i", "-p", "$A", "-r", "$A"
        ])));
        assert!(!filters_this_invocation(&args(&[
            "run",
            "--interactive",
            "-p",
            "$A"
        ])));
        assert!(!filters_this_invocation(&args(&["-i", "-p", "$A", "src/"])));
        // Clustered too: `-ip X` is how the session is usually opened.
        assert!(!filters_this_invocation(&args(&["run", "-ip", "$A"])));
        // ... while in `-pi` the `i` is `-p`'s attached value, which is an ordinary search.
        assert!(filters_this_invocation(&args(&["run", "-pi", "src/"])));
        // Past `--` it is a path again, and `-U` applies every rewrite without asking.
        assert!(filters_this_invocation(&args(&[
            "run", "-p", "$A", "--", "-i"
        ])));
        assert!(filters_this_invocation(&args(&[
            "run", "-U", "-p", "$A", "-r", "$A"
        ])));
    }

    /// A directory whose name no subcommand has is a path like any other, and the search over it
    /// is routed to the filter.
    #[test]
    fn test_a_directory_named_like_no_subcommand_is_a_path() {
        assert!(filters_this_invocation(&args(&["-p", "$A", "docs"])));
        assert!(filters_this_invocation(&args(&["run", "-p", "$A", "docs"])));
    }

    /// A line that starts with an option and names a pattern or a kind is one ast-grep runs
    /// as `run` (#4162), so a path spelled like a subcommand is a path there too.
    #[test]
    fn test_a_line_ast_grep_runs_as_run_keeps_its_subcommand_named_paths() {
        assert!(filters_this_invocation(&args(&[
            "-p",
            "println!($$$)",
            "src",
            "test"
        ])));
        for sub in OTHER_SUBCOMMANDS {
            assert!(
                filters_this_invocation(&args(&["-p", "$A", sub])),
                "-p {sub}"
            );
            assert!(
                filters_this_invocation(&args(&["--pattern", "$A", sub])),
                "--pattern {sub}"
            );
            assert!(
                filters_this_invocation(&args(&["-k", "identifier", sub])),
                "-k {sub}"
            );
            assert!(
                filters_this_invocation(&args(&["--kind=identifier", sub])),
                "--kind= {sub}"
            );
        }
        // ast-grep inserts `run` only when the line starts with an option.
        assert!(!filters_this_invocation(&args(&["lsp", "-p", "$A"])));
    }

    #[test]
    fn test_a_global_option_value_does_not_hide_the_subcommand() {
        // The other direction, and the one that costs correctness: an option ahead of the
        // subcommand must not let `lsp` slide into first position unnoticed. `-c/--config` is
        // the only global option that takes a value.
        assert!(!filters_this_invocation(&args(&[
            "--config", "sg.yml", "scan"
        ])));
        assert!(!filters_this_invocation(&args(&["-c", "sg.yml", "test"])));
        assert!(!filters_this_invocation(&args(&["-c", "sg.yml", "lsp"])));
        // The case the table is there for: a config file named `run` would otherwise stand in
        // first position and make `lsp` read as a search.
        assert!(!filters_this_invocation(&args(&["-c", "run", "lsp"])));
        assert!(!filters_this_invocation(&args(&["--config", "run", "lsp"])));
        // And an option this table does not know keeps the conservative answer.
        assert!(!filters_this_invocation(&args(&["--future-flag", "lsp"])));
    }

    /// The list itself, spelled out. The tests around it iterate it, so a name dropped from
    /// the list takes its assertions with it: only the few names hardcoded elsewhere would
    /// still fail something, and `outline` or `help` could go back to being captured with the
    /// suite green.
    #[test]
    fn test_the_passthrough_set_is_ast_greps_subcommand_list() {
        assert_eq!(
            OTHER_SUBCOMMANDS,
            [
                "scan",
                "test",
                "new",
                "lsp",
                "outline",
                "completions",
                "help"
            ]
        );
    }

    #[test]
    fn test_only_run_is_filtered() {
        assert!(filters_this_invocation(&args(&["run", "-p", "$A", "src/"])));
        assert!(filters_this_invocation(&args(&["-p", "$A", "src/"])));
        for sub in OTHER_SUBCOMMANDS {
            assert!(!filters_this_invocation(&args(&[sub])), "{sub}");
        }
        assert!(!filters_this_invocation(&args(&[
            "scan",
            "--report-style",
            "short"
        ])));
        // A directory named `run` does not make a scan one.
        assert!(!filters_this_invocation(&args(&["scan", "run"])));
        // `run --stdin` reads the source from the pipe capturing would close.
        assert!(!filters_this_invocation(&args(&[
            "run", "-p", "$A", "--stdin"
        ])));
    }

    /// A subcommand sitting behind a flag whose arity RTK does not know would land in first
    /// position and read as `run` -- handing an editor a closed stdin again.
    #[test]
    fn test_a_subcommand_behind_any_flag_is_still_a_subcommand() {
        for flag in [
            "--color",
            "--heading",
            "--no-ignore",
            "--globs",
            "--threads",
        ] {
            assert!(
                !filters_this_invocation(&args(&[flag, "always", "lsp"])),
                "{flag}"
            );
            assert!(
                !filters_this_invocation(&args(&[flag, "always", "scan"])),
                "{flag}"
            );
        }
    }

    /// Past `--` everything is a path, including one spelled `--json`: that is not a request
    /// for structured output, and treating it as one gave up the filter.
    #[test]
    fn test_json_is_read_from_tokens_not_raw_argv() {
        assert!(requests_json(&args(&["run", "-p", "$A", "--json"])));
        assert!(requests_json(&args(&["run", "-p", "$A", "--json=stream"])));
        assert!(requests_json(&args(&["-p", "$A", "--json", "src/"])));
        assert!(!requests_json(&args(&["run", "-p", "$A", "src/"])));
        assert!(!requests_json(&args(&["run", "-p", "$A", "--", "--json"])));
        assert!(!requests_json(&args(&["-p", "--json", "src/"])));
    }

    /// Past `--` everything is a path, so a directory named after a subcommand is one.
    #[test]
    fn test_a_path_past_the_boundary_is_not_a_subcommand() {
        assert!(filters_this_invocation(&args(&[
            "run", "-p", "$A", "--", "scan"
        ])));
        assert!(filters_this_invocation(&args(&["-p", "$A", "--", "lsp"])));
        assert!(filters_this_invocation(&args(&[
            "run", "-p", "$A", "--", "--stdin"
        ])));
    }

    #[test]
    fn test_real_fixture_savings() {
        let input = include_str!("../../../tests/fixtures/ast_grep_lazylock_raw.txt");
        let output = filter_ast_grep(input, DEFAULT_MAX_PER_FILE, DEFAULT_MAX_TOTAL);

        let input_tokens = count_tokens(input);
        let output_tokens = count_tokens(&output.text);
        let savings = 100.0 - (output_tokens as f64 / input_tokens as f64 * 100.0);

        // Measured at ~84% on this fixture. Pinned well above the 20% release floor so a
        // change that quietly stops compacting is caught here rather than in a release review.
        assert!(
            savings >= 60.0,
            "ast-grep filter: expected >=60% savings, got {:.1}% ({} -> {} tokens)",
            savings,
            input_tokens,
            output_tokens
        );

        // Every line the fixture holds is either printed or counted.
        let shown = output
            .text
            .lines()
            .filter(|l| MATCH_LINE_RE.is_match(l))
            .count();
        let total = input.lines().filter(|l| !l.trim().is_empty()).count();
        assert_eq!(
            shown + output.hidden_lines,
            total,
            "{} of {total} fixture lines went uncounted",
            total - shown - output.hidden_lines
        );
    }

    /// Each of `run`'s value-taking options owns the argument after it, in both spellings, so
    /// no value reads as a path and `--debug-query` leaves the next argument alone.
    #[test]
    fn test_run_option_values_are_not_paths() {
        let line = args(&[
            "run",
            "-j",
            "4",
            "--threads",
            "2",
            "-k",
            "call",
            "--kind",
            "id",
            "--no-ignore",
            "hidden",
            "--inspect",
            "summary",
            "--heading",
            "never",
            "--color",
            "never",
            "--debug-query",
            "src/",
        ]);
        let tokens = arg_tokenizer::tokenize_grammar(&line, &RUN_GRAMMAR);
        let free: Vec<&str> = tokens
            .iter()
            .filter(|t| t.is_free_positional())
            .map(|t| t.text)
            .collect();
        assert_eq!(free, ["run", "src/"]);
    }

    #[test]
    fn test_global_grammar_matches_its_table() {
        assert_takes_value_table(
            &GLOBAL_GRAMMAR,
            &[
                (TokenKind::Long, &["config"], Some(ValueSpec::value())),
                (TokenKind::Short, &["c"], Some(ValueSpec::value())),
            ],
        );
    }

    #[test]
    fn test_run_grammar_matches_its_table() {
        assert_takes_value_table(
            &RUN_GRAMMAR,
            &[
                (
                    TokenKind::Long,
                    &[
                        "after",
                        "before",
                        "color",
                        "config",
                        "context",
                        "globs",
                        "heading",
                        "inspect",
                        "kind",
                        "lang",
                        "no-ignore",
                        "pattern",
                        "rewrite",
                        "selector",
                        "strictness",
                        "threads",
                    ],
                    Some(ValueSpec::value()),
                ),
                (
                    TokenKind::Short,
                    &["A", "B", "C", "c", "j", "k", "l", "p", "r"],
                    Some(ValueSpec::value()),
                ),
                (TokenKind::Long, &["interactive", "stdin"], None),
                (TokenKind::Short, &["i"], None),
                (
                    TokenKind::Long,
                    &["debug-query", "json"],
                    Some(ValueSpec::attached_only()),
                ),
            ],
        );
    }
}
