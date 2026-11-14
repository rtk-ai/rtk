//! Matches shell commands against known RTK rewrite rules to decide how to handle them.

// A tool's flag grammar lives with its filter, next to the `run` grammar defined as its superset,
// so discover borrows golangci-lint's table from `cmds` rather than moving it into `core`.
use crate::cmds::go::golangci_cmd;
use crate::cmds::system::search::{Engine, is_bare_file_list};
use crate::core::toml_filter::{command_matches_filter, is_rtk_reserved_command, toml_disabled};
use crate::core::utils::composer_bin_dirs;
use regex::{Regex, RegexSet};
use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::iter::once;
use std::ops::Range;
use std::path::Path;
use std::sync::LazyLock;

use super::families::{self, AFTER_USER_PREFIX, LayerKind};
use super::rules::{IGNORED_EXACT, IGNORED_PREFIXES, RULES, RtkRule};
use super::shell_wrapper::parse_shell_wrapper;
use crate::core::arg_tokenizer::{self, Dialect, Grammar, TokenKind as ArgKind};
use crate::core::cmdline::bash_grammar::{ReservedWord, reserved_word};
use crate::core::cmdline::edit::{Edit, apply_edits};
use crate::core::cmdline::lexer::{
    CompoundSpan, JoinedLine, Nesting, PipeKind, QuoteScan, Reading, SubstitutionDepth, Token,
    TokenKind, Word, contains_unattestable_construct_in, content_bounds,
    function_definition_closer, is_heredoc_operator, is_ifs, join_continuations, quotes_balanced,
    read_nesting, redirect_has_file_target, redirect_takes_a_word, resolve_word_text,
    resolve_words, shell_split, split_for_classify, split_ifs, squeeze_blanks, starts_with_grammar,
    tokenize, tokenize_trimmed, trim_ifs, trim_ifs_end, trim_ifs_start, without_comments, words,
};
use crate::core::cmdline::rtk::{RtkInvocation, rtk_invocation};
use crate::core::cmdline::walker::{self, Line, Peel, Position};
use crate::core::deferred;

const PHP_TOOL_NAMES: [&str; 6] = ["phpunit", "phpstan", "ecs", "pest", "paratest", "pint"];

/// Result of classifying a command.
#[derive(Debug, PartialEq)]
pub enum Classification {
    Supported {
        /// The rule that matched, an index into [`RULES`]: the last of those whose pattern
        /// matches. The rewrite and the `exclude_commands` check act on this rule, so the
        /// rule is never looked up again (two rules can share an `rtk_equivalent`).
        rule: usize,
        rtk_equivalent: &'static str,
        category: &'static str,
        estimated_savings_pct: f64,
        status: super::report::RtkStatus,
    },
    Unsupported {
        base_command: String,
    },
    Ignored,
}

/// Average token counts per category for estimation when no output_len available.
pub fn category_avg_tokens(category: &str, subcmd: &str) -> usize {
    match category {
        "Git" => match subcmd {
            "log" | "diff" | "show" => 200,
            _ => 40,
        },
        "Cargo" => match subcmd {
            "test" => 500,
            _ => 150,
        },
        "Tests" => 800,
        "Files" => 100,
        "Build" => 300,
        "Infra" => 120,
        "Network" => 150,
        "GitHub" => 200,
        "GitLab" => 200,
        "PackageManager" => 150,
        _ => 150,
    }
}

static REGEX_SET: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new(RULES.iter().map(|r| r.pattern)).expect("invalid regex patterns")
});
static COMPILED: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    RULES
        .iter()
        .map(|r| Regex::new(r.pattern).expect("invalid regex"))
        .collect()
});
// Git global options that appear before the subcommand: -C <path>, -c <key=val>,
// --git-dir <dir>, --work-tree <dir>, and flag-only options (#163)
static GIT_GLOBAL_OPT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:-C[ \t\n]+[^ \t\n]+|-c[ \t\n]+[^ \t\n]+|--git-dir(?:=[^ \t\n]+|[ \t\n]+[^ \t\n]+)|--work-tree(?:=[^ \t\n]+|[ \t\n]+[^ \t\n]+)|--no-pager|--no-optional-locks|--bare|--literal-pathspecs)[ \t\n]+)+").unwrap()
});
// Strip pnpm global options that precede the subcommand so `pnpm -r install`,
// `pnpm --filter @app install`, `pnpm -w list` route to the same rules as their
// bare forms. Only a fixed, known set is stripped — never an unknown `-x`, so a
// non-install flag-first command can't be mis-rewritten into a filter with savings.
static PNPM_GLOBAL_OPT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:-r|--recursive|-w|--workspace-root|--filter(?:=[^ \t\n]+|[ \t\n]+[^ \t\n]+)|-F(?:=[^ \t\n]+|[ \t\n]+[^ \t\n]+))[ \t\n]+)+").unwrap()
});
// Issue #1362: each capture expects a SINGLE file argument (`[^ \t\n]+$`). Multi-file
// invocations like `head -3 a b c` fail to match so the segment is passed through
// to the native `head`/`tail` binary — which already handles multi-file with
// `==> name <==` banners that a single `rtk read` window cannot reproduce.
static HEAD_N: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^head[ \t\n]+-(\d+)[ \t\n]+([^ \t\n]+)$").unwrap());
static HEAD_LINES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^head[ \t\n]+--lines=(\d+)[ \t\n]+([^ \t\n]+)$").unwrap());
// `-n N` and `--lines N` are the spellings `tail` already accepted below; `head`
// silently fell through to no rewrite at all without them.
static HEAD_N_SPACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^head[ \t\n]+-n[ \t\n]+(\d+)[ \t\n]+([^ \t\n]+)$").unwrap());
static HEAD_LINES_SPACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^head[ \t\n]+--lines[ \t\n]+(\d+)[ \t\n]+([^ \t\n]+)$").unwrap());
// Bare `head FILE` means ten lines, not the whole file. Restricted to a single
// operand: multi-file and optioned forms stay with the native binary.
static HEAD_BARE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^head[ \t\n]+([^ \t\n]+)$").unwrap());

/// A rewritten head/tail command, with the space the trailing redirect kept
/// after it needs.
///
/// `head -n 1 f>out` leaves a redirect with no blank before it, and these
/// rewrites end in a bare number, so plain concatenation yields
/// `--head-lines 1>out` — which the shell reads as an fd-1 redirect, leaving
/// `--head-lines` with no value. A separating space keeps the flag intact.
///
/// Deliberately not applied to the shared prefix rewrites: those keep the
/// original argument/redirect boundary, where inserting a space could split a
/// descriptor-duplication form such as `1>&2` and demote the descriptor number
/// into an argument.
fn space_before_redirect(mut rewritten: String, redirect_suffix: &str) -> String {
    if !redirect_suffix.is_empty() && !redirect_suffix.starts_with(is_ifs) {
        rewritten.push(' ');
    }
    rewritten
}

/// Whether an operand is safe to hand to `rtk read` as one concrete file.
///
/// One whitespace-delimited token is not one shell operand: `*.rs`, `{a,b}` and
/// `$FILES` each expand to several at execution time, and `rtk read`
/// concatenates files where `head`/`tail` print `==> name <==` banners.
///
/// The token is raw shell source, not the argument the callee receives, so
/// character-class blocklists kept missing cases: `'--'` and `\--help` hide an
/// option behind a quote or backslash, and a leading `#` opens a comment that
/// swallows the flags this rewrite appends. Hence an allowlist: only characters
/// that cannot change the operand's word count or turn it into an option are
/// accepted, and anything else is left to the native binary. `~` is the one
/// shell-active character kept, because tilde expansion yields exactly one word
/// and the operand is passed through unchanged. Unicode alphanumerics stay
/// eligible so non-ASCII filenames still route.
///
/// The cost is deliberate: a quoted literal like `'literal*.txt'` also stays
/// native even though the quoting would prevent expansion. Losing a rewrite is
/// recoverable; changing what the user's command does is not.
fn is_single_file_operand(operand: &str) -> bool {
    if operand.is_empty() || operand.starts_with('-') {
        return false;
    }
    operand.chars().all(|c| {
        c.is_alphanumeric()
            || matches!(c, '.' | '_' | '/' | '-' | '~' | '+' | '@' | ':' | ',' | '=')
    })
}
static TAIL_N: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^tail[ \t\n]+-(\d+)[ \t\n]+([^ \t\n]+)$").unwrap());
static TAIL_N_SPACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^tail[ \t\n]+-n[ \t\n]+(\d+)[ \t\n]+([^ \t\n]+)$").unwrap());
static TAIL_LINES_EQ: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^tail[ \t\n]+--lines=(\d+)[ \t\n]+([^ \t\n]+)$").unwrap());
static TAIL_LINES_SPACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^tail[ \t\n]+--lines[ \t\n]+(\d+)[ \t\n]+([^ \t\n]+)$").unwrap());

#[derive(Debug, Clone, Copy)]
struct GolangciRunParts<'a> {
    global_segment: &'a str,
    run_segment: &'a str,
}

/// Classify a single (already-split) command, one that starts where a
/// pipeline does.
pub fn classify_command(cmd: &str) -> Classification {
    classify_command_from(cmd, Position::START)
}

/// Classify a single (already-split) command that a walk reached at `pos`:
/// behind an assignment, `time` is the program `time`.
///
/// The command is read past the reserved words bash runs a pipeline after
/// (`time` and its options, `then`, `do`, ...) and past its assignments and
/// `env` words, as the rewrite's walk reads them, so `time cargo test` is
/// `cargo test`.
fn classify_command_from(cmd: &str, mut pos: Position) -> Classification {
    let tokens = tokenize(cmd);
    let words = words(cmd, &tokens);
    let line = Line {
        text: cmd,
        words: &words,
        tokens: &tokens,
    };
    let mut at = 0;
    loop {
        let peel = match walker::peel_reserved(&line, at, pos, LayerKind::ReservedWord) {
            walker::ReservedPeel::Peeled(peel) => Some(peel),
            // A refused reserved word is no other layer either, as in `peel_tiers`.
            walker::ReservedPeel::Refused => None,
            walker::ReservedPeel::NotReserved => walker::peel_assignments(
                &line,
                at,
                families::ALL,
                pos,
                walker::AssignmentMode::Attested,
                LayerKind::Assignments,
            ),
        };
        let Some(peel) = peel else { break };
        at = peel.end;
        pos = peel.next;
    }
    classify_command_words(cmd, &tokens, &words[at..], pos)
}

/// Whether `cmd` is one of the commands the report leaves out.
fn is_ignored(cmd: &str) -> bool {
    IGNORED_EXACT.contains(&cmd)
        || IGNORED_PREFIXES
            .iter()
            .any(|prefix| cmd.starts_with(prefix))
}

/// [`classify_command_from`] for the command made of `words`, read past its
/// reserved words and assignments already, which stands at `pos`: the
/// rewrite's walk has done that reading when it decides about a command.
fn classify_command_words(
    text: &str,
    tokens: &[Token<'_>],
    words: &[Word<'_>],
    pos: Position,
) -> Classification {
    let (Some(first), Some(last)) = (words.first(), words.last()) else {
        return Classification::Ignored;
    };
    let cmd_clean = &text[first.start..last.end];

    // A command that runs rtk is not an opportunity.
    if rtk_invocation(words).is_some() {
        return Classification::Ignored;
    }

    // A command that starts with a reserved word the walk does not step over
    // is grammar around commands, not a command: `rtk until …` or `rtk esac`
    // would break the construct. Nor is one that starts with the `((` of an
    // arithmetic command, which runs no command. `read_grammar`'s rules
    // decide both, so `[[(-f a)]]` starts with `[[`, a quoted `"if"` is an
    // ordinary word, `((ls) )` is two subshells, and after `|` `time` is a
    // program. Behind an assignment no word is reserved. A command word that
    // is an option (`time -f %e cmd` runs a command named `-f`) is none.
    let from = tokens.partition_point(|tok| tok.offset < first.start);
    if (pos.simple_command && starts_with_grammar(&tokens[from..], pos.pipeline))
        || head_is_an_option(first.text)
    {
        return Classification::Ignored;
    }

    if is_ignored(cmd_clean) {
        return Classification::Ignored;
    }

    classify_clean(cmd_clean)
}

/// Classifies `cmd_clean`, a command read past what precedes its program,
/// against the rules.
fn classify_clean(cmd_clean: &str) -> Classification {
    // Normalize absolute binary paths: /usr/bin/grep → grep (#485)
    let cmd_normalized = strip_absolute_path(cmd_clean);
    // Strip git global options: git -C /tmp status → git status (#163)
    let cmd_normalized = strip_git_global_opts(&cmd_normalized);
    // Normalize PHP tool paths: vendor/bin/phpunit, bin/phpunit, or composer
    // custom bin-dir → phpunit (so one rule matches every Composer layout).
    let cmd_normalized = normalize_php_tool_command(&cmd_normalized);
    // Strip golangci-lint global options before `run` so classify/rewrite stays
    // aligned with the runtime wrapper behavior.
    let cmd_normalized = strip_golangci_global_opts(&cmd_normalized);
    // Strip pnpm global options (-r, --filter, -w) before the subcommand so
    // `pnpm -r install` classifies like `pnpm install` — but only adopt the
    // stripped form when it routes to the `rtk pnpm` rule itself. For the tool
    // rules reachable via `pnpm exec`/`pnpm run` (`pnpm -r exec vitest`,
    // `pnpm -r lint`, …) the rewrite matches the original flag-first text and
    // never fires, so classifying the stripped form there would report a
    // Supported saving the hook can't deliver — misleading `rtk discover` and
    // `rtk session`, which count `Supported` as covered. See #3275.
    let cmd_pnpm_stripped = strip_pnpm_global_opts(&cmd_normalized);
    let cmd_normalized =
        if cmd_pnpm_stripped != cmd_normalized && matches_pnpm_rule(&cmd_pnpm_stripped) {
            cmd_pnpm_stripped
        } else {
            cmd_normalized
        };
    // Match on the canonical Cargo command, but emit the original shell text when rewriting.
    let cmd_normalized = normalize_cargo_command(&cmd_normalized);
    let cmd_clean = cmd_normalized.as_str();

    // Exclude cat/head/tail with redirect operators — these are writes, not reads (#315)
    if matches!(split_ifs(cmd_clean).next(), Some("cat" | "head" | "tail")) {
        let has_redirect = split_ifs(cmd_clean)
            .skip(1)
            .any(|t| t.starts_with('>') || t == "<" || t.starts_with(">>"));
        if has_redirect {
            return Classification::Unsupported {
                base_command: split_ifs(cmd_clean).next().unwrap_or("cat").to_string(),
            };
        }
    }

    // Fast check with RegexSet — take the last (most specific) match
    let matches: Vec<usize> = REGEX_SET.matches(cmd_clean).into_iter().collect();
    if let Some(&idx) = matches.last() {
        let rule = &RULES[idx];

        // Extract subcommand for savings override and status detection
        let (savings, status) = if let Some(caps) = COMPILED[idx].captures(cmd_clean) {
            if let Some(sub) = caps.get(1) {
                // One space between words, so a two-word capture ("pm  ls")
                // still matches its single-spaced key in the tables below.
                let subcmd_owned = squeeze_blanks(sub.as_str());
                let subcmd = subcmd_owned.as_str();
                // Check if this subcommand has a special status
                let status = rule
                    .subcmd_status
                    .iter()
                    .find(|(s, _)| *s == subcmd)
                    .map(|(_, st)| *st)
                    .unwrap_or(super::report::RtkStatus::Existing);

                // A passthrough subcommand runs unfiltered, so it cannot save
                // anything. Deriving that from the status keeps the two from
                // drifting: a rule that marks a subcommand passthrough without
                // also zeroing its entry in `subcmd_savings` would otherwise
                // inherit the rule's headline percentage.
                let savings = if status == super::report::RtkStatus::Passthrough {
                    0.0
                } else {
                    rule.subcmd_savings
                        .iter()
                        .find(|(s, _)| *s == subcmd)
                        .map(|(_, pct)| *pct)
                        .unwrap_or(rule.savings_pct)
                };

                (savings, status)
            } else {
                (rule.savings_pct, super::report::RtkStatus::Existing)
            }
        } else {
            (rule.savings_pct, super::report::RtkStatus::Existing)
        };

        Classification::Supported {
            rule: idx,
            rtk_equivalent: rule.rtk_cmd,
            category: rule.category,
            estimated_savings_pct: savings,
            status,
        }
    } else {
        // Extract base command for unsupported
        let base = extract_base_command(cmd_clean);
        if base.is_empty() {
            Classification::Ignored
        } else {
            Classification::Unsupported {
                base_command: base.to_string(),
            }
        }
    }
}

/// Extract the base command (first word, or first two if it looks like a subcommand pattern).
fn extract_base_command(cmd: &str) -> &str {
    let parts: Vec<&str> = cmd.splitn(3, is_ifs).collect();
    match parts.len() {
        0 => "",
        1 => parts[0],
        _ => {
            let second = parts[1];
            // If the second token looks like a subcommand (no leading -)
            if !second.starts_with('-') && !second.contains('/') && !second.contains('.') {
                // Return "cmd subcmd"
                let end = cmd
                    .find(is_ifs)
                    .and_then(|i| {
                        let rest = &cmd[i..];
                        let trimmed = trim_ifs_start(rest);
                        trimmed
                            .find(is_ifs)
                            .map(|j| i + (rest.len() - trimmed.len()) + j)
                    })
                    .unwrap_or(cmd.len());
                &cmd[..end]
            } else {
                parts[0]
            }
        }
    }
}

/// Quote-aware heredoc detection — `<<` inside quotes is not a heredoc.
fn tokens_have_heredoc(tokens: &[Token<'_>]) -> bool {
    tokens
        .iter()
        .any(|t| t.kind == TokenKind::Redirect && is_heredoc_operator(t.value))
}

/// One command of a call, with what a report needs to know about it.
pub(crate) struct ChainPart<'a> {
    pub(crate) text: &'a str,
    /// Where `text` starts in the call's line, the text the rewrite's edits are spans of.
    start: usize,
    /// Its tokens, as a range of the call's lex.
    tokens: Range<usize>,
    /// Whether it is a stage of a pipeline after the first, so it reads the output of
    /// the stage before it.
    pub(crate) consumes_pipe: bool,
}

/// The commands of a call, as [`chain_parts`] cuts them.
pub(crate) fn split_command_chain_parts<'a>(line: &'a JoinedLine<'_>) -> Vec<ChainPart<'a>> {
    let lex = CompoundLex::new(&line.text);
    chain_parts(&lex, &call_lines(&lex, line))
}

/// How the report reads the lines of `line`, which `lex` lexes: as the rewrite does
/// ([`read_lines`]), except that a block that could not be joined is one text.
fn call_lines(lex: &CompoundLex<'_>, line: &JoinedLine<'_>) -> Lines {
    match read_lines(lex) {
        Lines::Units(_) if !line.joined => Lines::Refused,
        lines => lines,
    }
}

/// The commands of `lex`, read as `lines`, cut where the rewrite cuts it: each is a segment of the
/// rewrite's own reading ([`cut_line`], over the lex and reading it works from), every
/// stage of a pipeline included, the middle ones too. A block is read line by line as
/// the rewrite reads it ([`block_lines`]): a line is a command unit, a trailing operator
/// joins the next line, and a blank or comment-only line is none. The `\r` of a CRLF is
/// the last byte of its line, in its last word or its comment, as bash reads it. What the
/// rewrite leaves whole is one text, as it leaves it: a block it refuses to read line by
/// line, a multi-line call that could not be joined, and a heredoc or `$((` call.
///
/// What the cut reads past is no command: what follows a subshell's `)`, and a part that
/// holds only a comment or a group's own syntax ([`holds_no_command`]). A call of
/// comments alone has none.
fn chain_parts<'a>(lex: &CompoundLex<'a>, lines: &Lines) -> Vec<ChainPart<'a>> {
    let mut parts = Vec::new();
    match lines {
        Lines::Opaque | Lines::Refused => {
            if let (Some(whole), Some((first, _))) = (lex.whole(), content_bounds(&lex.tokens)) {
                let part = Part::new(0..whole.tokens.len(), false);
                push_chain_part(&whole, first, part, false, &mut parts);
            }
        }
        Lines::Whole => {
            if let (Some(whole), Some((first, _))) = (lex.whole(), content_bounds(&lex.tokens)) {
                push_chain_parts(&whole, first, &mut parts);
            }
        }
        Lines::Units(units) => {
            for unit in units {
                let tokens = &lex.tokens[unit.clone()];
                if let (Some(slice), Some((first, _))) =
                    (Slice::new(lex.text, tokens), content_bounds(tokens))
                {
                    push_chain_parts(&slice, unit.start + first, &mut parts);
                }
            }
        }
    }
    parts
}

/// The parts of one unit of a call, whose first token is the `base`th of the call's lex:
/// the commands of its cuts.
fn push_chain_parts<'a>(unit: &Slice<'a, '_>, base: usize, parts: &mut Vec<ChainPart<'a>>) {
    let read = LineRead::new(unit);
    for cut in cut_line(unit, &read) {
        match cut {
            Cut::Command(part) => push_chain_part(unit, base, part, false, parts),
            Cut::Pipeline(analysis) => {
                for (index, stage) in analysis.stages.into_iter().enumerate() {
                    push_chain_part(unit, base, stage, index > 0, parts);
                }
            }
        }
    }
}

/// The part of `unit` that `part` cuts, as a [`ChainPart`], unless it is no command:
/// nothing bash reads there, or a group's own syntax. `consumes_pipe` says whether it is a
/// pipeline's stage after the first. `base` is the place of the unit's first token in
/// the call's lex.
fn push_chain_part<'a>(
    unit: &Slice<'a, '_>,
    base: usize,
    part: Part,
    consumes_pipe: bool,
    parts: &mut Vec<ChainPart<'a>>,
) {
    if part.after_subshell {
        return;
    }
    let Some((first, last)) = content_bounds(&unit.tokens[part.range.clone()]) else {
        return;
    };
    let tokens = part.range.start + first..part.range.start + last + 1;
    let command = Slice {
        text: unit.text,
        tokens: &unit.tokens[tokens.clone()],
    };
    let words = command.words();
    if holds_no_command(&words) {
        return;
    }
    parts.push(ChainPart {
        text: command.as_str(),
        start: command.start(),
        tokens: base + tokens.start..base + tokens.end,
        consumes_pipe,
    });
}

/// Whether the part with these `words` holds no command: it has no word, only a comment;
/// its words are all reserved (`do`, `then`, `{`); or its first closes a group of command
/// lists (`}`, `done`, `fi`, `esac`), after which bash reads no command, only that group's
/// redirects (`} > test.log`, `done < list.txt`), which belong to the commands inside it.
fn holds_no_command(words: &[Word<'_>]) -> bool {
    let Some(first) = words.first() else {
        return true;
    };
    match reserved_word(first.text) {
        Some(first) if first.closes_command_lists() => true,
        Some(_) => words.iter().all(|word| reserved_word(word.text).is_some()),
        None => false,
    }
}

/// The text of each command of `cmd`, as [`read_call`] cuts them.
#[cfg(test)]
pub(crate) fn split_command_chain(cmd: &str) -> Vec<String> {
    split_command_chain_parts(&JoinedLine::of(cmd))
        .into_iter()
        .map(|p| p.text.to_string())
        .collect()
}

/// A call's commands, and which of them the rewrite acts on.
pub(crate) struct Call<'a> {
    pub(crate) parts: Vec<ChainPart<'a>>,
    /// One reading per part: the command it runs, and what that classifies as.
    pub(crate) reads: Vec<PartRead<'a>>,
    /// One flag per part: whether the rewrite edits it ([`parts_edited`]).
    ///
    /// Position decides it. `tail -1` alone becomes `rtk read`, but in
    /// `cargo test 2>&1 | tail -1` the rewriter takes the producer and leaves the
    /// consumer alone: RTK filters what `cargo` writes, and rewriting the stage
    /// that reads it would change what the pipeline prints. In
    /// `cargo test | grep FAILED` it is the other way round, because `rtk grep` is
    /// one of the rules that are safe to run at the end of a pipeline. A command
    /// the rewriter passes over offers nothing to save.
    pub(crate) reached: Vec<bool>,
    /// One flag per part: whether the rewrite would edit it if the `RTK_DISABLED=`
    /// assignments in front of it were not there. A bypassed part ([`PartRead::bypassed`]:
    /// its walk stopped at such a run, which is the rewrite's own refusal, #345) is flagged
    /// when an edit falls in it once the rewrite is asked again over the same lex with
    /// every such stop read past ([`Walk::run`]), in the part's own position in the call.
    /// The others are flagged as in [`Call::reached`].
    pub(crate) reached_without_bypass: Vec<bool>,
}

/// The commands of `line` ([`chain_parts`]) and the ones the rewrite acts on,
/// read off one lex of the line: the rewrite runs over the lex and the lines the commands
/// are cut from, so each of its edits lies in the command it was made in.
///
/// The rewrite is put to the rewriter rather than re-derived from `PipelineSafety`, so the
/// two cannot drift: a second copy of the rule is a second thing to keep in step. It is
/// asked about the whole line at once, because what happens to one command depends on the
/// ones around it. A line that could not be joined is not rewritten.
///
/// A call with a bypassed command ([`PartRead::bypassed`]) draws one more rewrite of the
/// line ([`Call::reached_without_bypass`]); a call with none is rewritten
/// once.
pub(crate) fn read_call<'a>(
    line: &'a JoinedLine<'_>,
    excluded: &[ExcludePattern],
    normalized_prefixes: &[String],
) -> Call<'a> {
    let lex = CompoundLex::new(&line.text);
    let lines = call_lines(&lex, line);
    let parts = chain_parts(&lex, &lines);
    let mut rewriter = Rewriter::new(excluded, normalized_prefixes, 0);
    let reached = parts_reached(&parts, &lex, &lines, line.joined, &mut rewriter);
    let reads: Vec<PartRead<'a>> = parts
        .iter()
        .map(|part| {
            let tokens = Slice {
                text: lex.text,
                tokens: &lex.tokens[part.tokens.clone()],
            };
            read_part(&tokens, excluded, normalized_prefixes, part.consumes_pipe)
        })
        .collect();
    let mut reached_without_bypass = reached.clone();
    if reads.iter().any(|read| read.bypassed) {
        let mut resumed = Rewriter::new(excluded, normalized_prefixes, 0);
        resumed.at_bypass = AtBypass::ReadPast;
        let edited = parts_reached(&parts, &lex, &lines, line.joined, &mut resumed);
        for (index, read) in reads.iter().enumerate() {
            if read.bypassed {
                reached_without_bypass[index] = edited[index];
            }
        }
    }
    Call {
        parts,
        reads,
        reached,
        reached_without_bypass,
    }
}

/// What the report reads of one command of a call, off the rewrite's own decision about it
/// ([`decide_segment`]), made under the same configuration.
pub(crate) struct PartRead<'a> {
    /// The command it runs, from its first word to the end of the part: the word the
    /// decision settled at, which is the command under every layer the walk reads through
    /// (`timeout 30 cargo test` runs `cargo test`), the command behind a user prefix
    /// (`nice -n 19 ionice git status` under that prefix runs `git status`), or a routable
    /// wrapper the fall-through matched whole (`uv run …`). Where nothing settled (no
    /// rule, the command excluded, a bypass refused) it is the command the walk the
    /// decision ended in stops at: the first walk's, or the one behind a user prefix the
    /// search read, when it found a command (`nice -n 19 ionice frobnicate x` under that
    /// prefix is `frobnicate x`). That is none where it is an option, a redirect, grammar
    /// (`timeout 5 [[ -f x ]]`, where bash runs a program named `[[`) or an assignment
    /// behind a wrapper (`nice FOO=1 git status`, where it names the program): the call
    /// stays in the report's tables as the last layer's, as written, unless that layer is a
    /// reserved word (`time -f %e cargo test`, `if -v cargo`), which is bash's grammar
    /// and has no row. Where the walk stops at a layer with nothing after it, or at its
    /// depth limit with the command unseen, it is the whole part. Assignments alone run
    /// nothing.
    pub(crate) command: &'a str,
    /// What [`PartRead::command`] classifies as.
    pub(crate) class: Classification,
    /// Whether the command runs rtk, and whether that is its escape hatch.
    pub(crate) rtk: Option<RtkInvocation>,
    /// Whether the rewrite refuses the part at an `RTK_DISABLED=` run, in its walk of
    /// the part or in one of a search for a fall-through. The decision is then read with
    /// the run past ([`AtBypass::ReadPast`]): the command is the one the part would run
    /// without the bypass. rtk does not read `RTK_DISABLED`, so a command that runs rtk is
    /// not bypassed; `rtk bypass` behind one is.
    pub(crate) bypassed: bool,
}

impl PartRead<'_> {
    /// Whether the command runs rtk, and not as its escape hatch `rtk bypass`.
    pub(crate) fn runs_rtk(&self) -> bool {
        self.rtk.is_some_and(|rtk| !rtk.bypass)
    }
}

/// What the report reads of the command `part`, in a call rewritten under `excluded` and
/// the transparent `prefixes`: the word the rewrite's decision about it lands on, whether
/// or not the rewrite ever visits it.
fn read_part<'a>(
    part: &Slice<'a, '_>,
    excluded: &[ExcludePattern],
    prefixes: &[String],
    consumes_pipe: bool,
) -> PartRead<'a> {
    let words = part.words();
    let line = part.line(&words);
    let context = if consumes_pipe {
        RewriteContext::PipelineFinal
    } else {
        RewriteContext::Normal
    };
    let decide = |at_bypass| decide_segment(&line, excluded, prefixes, context, 0, at_bypass);
    let mut outcome = decide(AtBypass::Stop);
    let bypassed = outcome.bypass;
    if bypassed {
        outcome = decide(AtBypass::ReadPast);
    }
    let at = match (outcome.word, outcome.stop) {
        (Some(word), _) => word,
        (None, Stop::Command(at)) => {
            let reads_no_command = command_from(&line, at).is_some_and(|command| {
                head_is_an_option(words[at].text)
                    || walker::is_assignment_word(words[at].text)
                    || command
                        .tokens
                        .first()
                        .is_some_and(|tok| tok.kind == TokenKind::Redirect)
                    || starts_with_grammar(command.tokens, true)
            });
            match outcome.layer {
                Some(layer) if reads_no_command => layer,
                _ => at,
            }
        }
        (None, _) => 0,
    };
    let at = at.min(words.len().saturating_sub(1));
    // Assignments with no command behind them run nothing.
    let runs_nothing = outcome.word.is_none()
        && matches!(outcome.stop, Stop::Nothing(layer) if layer.kind == LayerKind::Assignments);
    let command = &words[at..];
    let rtk = rtk_invocation(command);
    PartRead {
        command: &part.text[command[0].start..command[command.len() - 1].end],
        class: if runs_nothing {
            Classification::Ignored
        } else {
            classify_command_words(line.text, line.tokens, command, context.position())
        },
        rtk,
        // rtk does not read `RTK_DISABLED`: an `rtk` behind one is not bypassed.
        bypassed: bypassed && !rtk.is_some_and(|rtk| !rtk.bypass),
    }
}

/// One flag per part of `parts`: whether `rewriter`, run over the lexed line `lex` read as
/// `lines`, edits it. A line the rewrite makes no text of is left as written, whatever
/// edits it recorded, and a line that could not be `joined` is not rewritten.
fn parts_reached(
    parts: &[ChainPart<'_>],
    lex: &CompoundLex<'_>,
    lines: &Lines,
    joined: bool,
    rewriter: &mut Rewriter<'_>,
) -> Vec<bool> {
    let rewritten = joined && rewrite_lex(lex, lines, rewriter).is_some();
    parts_edited(parts, if rewritten { &rewriter.edits } else { &[] })
}

/// The part of `parts` that the offset `at` of the call's line falls in: the last one that
/// starts at or before it (the parts come in the order of the line).
fn part_at(parts: &[ChainPart<'_>], at: usize) -> Option<usize> {
    let index = parts
        .partition_point(|part| part.start <= at)
        .checked_sub(1);
    debug_assert!(
        index.is_some_and(|i| at <= parts[i].start + parts[i].text.len()),
        "the offset {at} lies in no command"
    );
    index
}

/// One flag per part of `parts`: whether one of `edits` falls in it.
///
/// An edit is a span of the call's line, and an edit made in a command lies inside the
/// command's own words, so its part is the one it starts in ([`part_at`]). An edit's rank
/// among the others says nothing of its part: a command the rewrite passes over has none,
/// and neither has a stage in the middle of a pipeline.
fn parts_edited(parts: &[ChainPart<'_>], edits: &[Edit]) -> Vec<bool> {
    debug_assert!(
        parts.windows(2).all(|pair| pair[0].start < pair[1].start),
        "the parts come in the order of the line"
    );
    let mut edited = vec![false; parts.len()];
    for edit in edits {
        if let Some(index) = part_at(parts, edit.span.start) {
            edited[index] = true;
        }
    }
    edited
}

fn normalize_php_tool_command(cmd: &str) -> String {
    normalize_php_tool_command_with_dirs(cmd, &composer_bin_dirs())
}

/// Peel a leading `php` interpreter wrapper off a Composer-tool invocation
/// (`php vendor/bin/phpunit …` → `vendor/bin/phpunit …`) so the tool path
/// normalizes to its bare name. Only meaningful for the resolved tools, where
/// a `php` prefix is always the interpreter (never `php artisan`/`run-tests.php`).
fn strip_php_wrapper(cmd: &str) -> &str {
    cmd.strip_prefix("php ").map_or(cmd, trim_ifs_start)
}

fn normalize_php_tool_command_with_dirs(cmd: &str, bin_dirs: &[std::path::PathBuf]) -> String {
    let first_space = cmd.find(is_ifs);
    let first_word = match first_space {
        Some(pos) => &cmd[..pos],
        None => cmd,
    };

    let Some(tool) = normalize_php_tool_word(first_word, bin_dirs) else {
        return cmd.to_string();
    };

    match first_space {
        Some(pos) => format!("{}{}", tool, &cmd[pos..]),
        None => tool.to_string(),
    }
}

fn normalize_php_tool_word<'a>(word: &str, bin_dirs: &'a [std::path::PathBuf]) -> Option<&'a str> {
    let normalized_word = normalize_php_tool_path(word);

    for tool in PHP_TOOL_NAMES {
        if normalized_word == tool {
            return Some(tool);
        }

        if bin_dirs
            .iter()
            .any(|bin_dir| matches_php_tool_path(&normalized_word, bin_dir, tool))
        {
            return Some(tool);
        }
    }

    None
}

fn matches_php_tool_path(word: &str, bin_dir: &Path, tool: &str) -> bool {
    let normalized_dir = normalize_php_tool_path(&bin_dir.to_string_lossy());
    let candidate = format!("{normalized_dir}/{tool}");
    word == candidate || word.ends_with(&format!("/{candidate}"))
}

fn normalize_php_tool_path(path: &str) -> String {
    let mut normalized = trim_ifs(path).replace('\\', "/");
    while let Some(stripped) = normalized.strip_prefix("./") {
        normalized = stripped.to_string();
    }

    if let Some((stem, ext)) = normalized.rsplit_once('.')
        && ["bat", "cmd", "exe", "ps1"]
            .iter()
            .any(|candidate| ext.eq_ignore_ascii_case(candidate))
    {
        normalized = stem.to_string();
    }

    normalized
}

/// Strip git global options before the subcommand (#163).
/// `git -C /tmp status` → `git status`, preserving the rest.
/// Returns the original string unchanged if not a git command.
fn strip_git_global_opts(cmd: &str) -> String {
    // Only applies to commands starting with "git "
    if !cmd.starts_with("git ") {
        return cmd.to_string();
    }
    let after_git = &cmd[4..]; // skip "git "
    let stripped = GIT_GLOBAL_OPT.replace(after_git, "");
    format!("git {}", trim_ifs(&stripped))
}

fn normalize_cargo_command(cmd: &str) -> String {
    // Bash blanks separate the command name; other whitespace can belong to it.
    // https://www.gnu.org/software/bash/manual/html_node/Definitions.html
    if cmd
        .strip_prefix("cargo")
        .is_some_and(|tail| tail.starts_with([' ', '\t']))
    {
        let tokens = tokenize(cmd);
        let raw_words = words(cmd, &tokens);
        let resolved = resolve_words(&raw_words[1..]);
        if let Some((command, index)) = crate::cmds::rust::cargo_cmd::CargoCommand::parse(&resolved)
        {
            // Preserve the raw suffix so argument-specific exclusions still see its
            // original quoting and spacing after the canonical command name.
            let word = raw_words[index + 1];
            return format!("cargo {}{}", command.as_str(), &cmd[word.end..]);
        }
    }
    cmd.to_owned()
}

/// Strip pnpm global options before the subcommand (mirror of `strip_git_global_opts`).
/// `pnpm -r install` → `pnpm install`; `pnpm --filter @app list` → `pnpm list`.
/// Classification only — the rewrite re-emits the ORIGINAL command, so the stripped
/// flags are preserved (e.g. `pnpm -r install` → `rtk pnpm -r install`).
/// Returns the original string unchanged if not a pnpm command.
fn strip_pnpm_global_opts(cmd: &str) -> String {
    // Gate on a literal `pnpm ` so that the form classify adopts is one the
    // rewrite also matches: `pnpm\t-r install` is left alone here and stays
    // Unsupported on both sides, rather than being classified `rtk pnpm` on a
    // shape the rewrite declines (#3275). Extra spaces are still tolerated via
    // `trim_ifs_start` (`pnpm  -r  install`), since `PNPM_GLOBAL_OPT` is
    // `^`-anchored and a leading space would skip the strip.
    if !cmd.starts_with("pnpm ") {
        return cmd.to_string();
    }
    let after_pnpm = trim_ifs_start(&cmd[5..]); // skip "pnpm ", then any extra blanks
    let stripped = PNPM_GLOBAL_OPT.replace(after_pnpm, "");
    format!("pnpm {}", trim_ifs(&stripped))
}

/// True when `cmd` (already normalized) routes to the `rtk pnpm` rule rather than
/// a tool rule reachable through `pnpm exec`/`pnpm run`. Gates the pnpm
/// global-option strip in `classify_command`: adopting the stripped form for a
/// tool rule would diverge from the rewrite, which matches the original
/// flag-first text and never fires there. See #3275.
fn matches_pnpm_rule(cmd: &str) -> bool {
    REGEX_SET
        .matches(cmd)
        .into_iter()
        .next_back()
        .is_some_and(|idx| RULES[idx].rtk_cmd == "rtk pnpm")
}

/// Strip golangci-lint global options before the `run` subcommand.
/// `golangci-lint --color never run ./...` → `golangci-lint run ./...`
/// Returns the original string unchanged if this is not a supported compact `run` invocation.
fn strip_golangci_global_opts(cmd: &str) -> String {
    match parse_golangci_run_parts(cmd) {
        Some(parts) => format!("golangci-lint {}", parts.run_segment),
        None => cmd.to_string(),
    }
}

/// golangci-lint's global flag grammar, built from [`golangci_cmd::GLOBAL_FLAGS_CLAIMING_DASH_DASH`]
/// so the flag names live in one place. A value-taking flag also claims a literal `--`:
/// cobra/pflag reads `--config --` as the config path `--`, not as an end-of-options boundary
/// (2.13.1: "can't read viper config: open --").
const GOLANGCI_GLOBAL_GRAMMAR: Grammar = Grammar::new(
    Dialect::Posix,
    &[golangci_cmd::GLOBAL_FLAGS_CLAIMING_DASH_DASH],
);

/// Parse supported golangci-lint invocations with optional global flags before `run`.
///
/// The words come from the shell lexer (quote-aware, so `--config "a path/x.yml"` stays one
/// word) and are then classified by the shared tokenizer under golangci-lint's own global flag
/// grammar; `spans` maps the `run` token back to a byte offset in `cmd`.
///
/// Those words keep their quotes and escapes, so no flag's value is read here -- only the
/// `run` keyword is compared, and the segments are re-sliced out of `cmd` by offset.
fn parse_golangci_run_parts(cmd: &str) -> Option<GolangciRunParts<'_>> {
    // The program's word is a slice of `cmd`, so a line without the name is
    // not lexed.
    if !cmd.contains("golangci") {
        return None;
    }
    golangci_run_parts(cmd, &words(cmd, &tokenize(cmd)))
}

/// [`parse_golangci_run_parts`] over the words of `text`, already found. It
/// reads words, not tokens: an unquoted glob like `*.yml` is one word however
/// many tokens it spans.
fn golangci_run_parts<'a>(text: &'a str, spans: &[Word<'a>]) -> Option<GolangciRunParts<'a>> {
    let texts: Vec<&str> = spans.iter().map(|word| word.text).collect();
    let binary = *texts.first()?;
    if binary != "golangci-lint" && binary != "golangci" {
        return None;
    }

    let tokens = arg_tokenizer::tokenize_grammar(&texts[1..], &GOLANGCI_GLOBAL_GRAMMAR);

    for token in &tokens {
        match token.kind {
            ArgKind::DashDash => return None,
            // A bare "-" is unrecognized-flag-like rather than a subcommand, matching
            // golangci_cmd::find_subcommand_index.
            ArgKind::Positional if token.is_free_positional() && token.text != "-" => {
                if token.text != "run" {
                    return None;
                }
                // `source_index` indexes `texts[1..]`, `spans` indexes `texts`. The globals
                // run from the first argument up to `run`, so they come out empty when `run`
                // is itself the first argument.
                let run = token.source_index + 1;
                // Each segment ends where its last word does, so an escaped blank there stays
                // in it.
                let global_segment = if run > 1 {
                    &text[spans.get(1)?.start..spans.get(run - 1)?.end]
                } else {
                    ""
                };
                let run_segment = &text[spans.get(run)?.start..spans.last()?.end];
                return Some(GolangciRunParts {
                    global_segment,
                    run_segment,
                });
            }
            _ => {}
        }
    }

    None
}

/// Normalize absolute binary paths: `/usr/bin/grep -rn foo` → `grep -rn foo` (#485)
/// Only strips if the first word contains a `/` (Unix path).
fn strip_absolute_path(cmd: &str) -> String {
    let first_space = cmd.find(is_ifs);
    let first_word = match first_space {
        Some(pos) => &cmd[..pos],
        None => cmd,
    };
    if first_word.contains('/') {
        // Extract basename
        let basename = first_word.rsplit('/').next().unwrap_or(first_word);
        if basename.is_empty() {
            return cmd.to_string();
        }
        match first_space {
            Some(pos) => format!("{}{}", basename, &cmd[pos..]),
            None => basename.to_string(),
        }
    } else {
        cmd.to_string()
    }
}

/// What an assignment spells to bypass the rewrite (#345).
const RTK_DISABLED_MARKER: &str = "RTK_DISABLED=";
/// The same assignment spelled as an append.
const RTK_DISABLED_APPEND_MARKER: &str = "RTK_DISABLED+=";

/// For each of `words`, a run of assignments and `env` words, whether it assigns
/// `RTK_DISABLED`, by that exact name: `XRTK_DISABLED=1` and
/// `MSG='RTK_DISABLED=1'` are not the bypass.
fn sets_rtk_disabled<'w>(words: &'w [Word<'_>]) -> impl Iterator<Item = bool> + 'w {
    // Behind a run word (`env`) the words are that program's operands: it sets
    // a variable named `RTK_DISABLED+`, and does not append.
    //
    // The words are read as written, where a wrapper's head is read with its
    // quotes removed: `env 'RTK_DISABLED=1' git status` really sets the
    // variable, but the walk ends at `env` (a quoted operand is no assignment
    // word to it), the line is left as written and no warning is printed.
    // Reading the operands unquoted would peel `env` and rewrite the command
    // behind it, which is left as written today, so the asymmetry stays.
    let mut shell_assignments = true;
    words.iter().map(move |word| {
        let sets = word.text.starts_with(RTK_DISABLED_MARKER)
            || (shell_assignments && word.text.starts_with(RTK_DISABLED_APPEND_MARKER));
        shell_assignments &= walker::is_assignment_word(word.text);
        sets
    })
}

/// Whether one of `words`, a run of assignments and `env` words, assigns
/// `RTK_DISABLED` ([`sets_rtk_disabled`]).
fn words_set_rtk_disabled(words: &[Word<'_>]) -> bool {
    sets_rtk_disabled(words).any(|sets| sets)
}

/// Whether one of the words of an env prefix is the `RTK_DISABLED=` assignment, or its
/// appending form `RTK_DISABLED+=`. By words, because the prefix can hold a whole quoted
/// value: `MSG='use RTK_DISABLED=1'` assigns `MSG` and disables nothing.
fn prefix_contains_rtk_disabled(prefix_part: &str) -> bool {
    words_set_rtk_disabled(&words(prefix_part, &tokenize(prefix_part)))
}

/// Whether any command of `cmd` has an `RTK_DISABLED` assignment run with a command behind it.
/// `gain` passes whole lines, so each command is cut where the rewrite cuts it.
pub fn cmd_has_rtk_disabled_prefix(cmd: &str) -> bool {
    // A line without the name has no such prefix, and that is nearly every line: no need to lex it.
    if !cmd.contains("RTK_DISABLED") {
        return false;
    }
    let joined = JoinedLine::of(cmd);
    let lex = CompoundLex::new(&joined.text);
    let lines = call_lines(&lex, &joined);
    chain_parts(&lex, &lines).into_iter().any(|part| {
        let (prefix, command) = split_env_prefix(part.text);
        !command.is_empty() && prefix_contains_rtk_disabled(prefix)
    })
}

/// Split the leading `env` and `NAME=value` assignments off a command, as
/// `(prefix, command)`. [`env_run_end`] decides where they end.
///
/// `sudo` is deliberately not stripped. `sudo rtk docker ps` fails at runtime
/// because `rtk` is not on root's `secure_path`, and where it is, it would run
/// rtk as root (#146).
pub fn split_env_prefix(cmd: &str) -> (&str, &str) {
    let words = words(cmd, &tokenize(cmd));
    let (Some(first), Some(last)) = (words.first(), words.last()) else {
        return ("", "");
    };
    // Both halves end where a word does, so a trailing escaped blank (`f\ `)
    // stays in the command.
    match env_run_end(&words) {
        // Up to where the command starts, not where the last assignment ends, so
        // that whoever puts the two back together need not know what separated them.
        Some(end) => (&cmd[first.start..end], &cmd[end..last.end]),
        None => ("", &cmd[first.start..last.end]),
    }
}

/// Whether `word` belongs to the compatibility env-prefix reader: `env` under
/// any spelling bash runs it as, or an assignment the reader can attest. The
/// rewrite and permission gate use the walker directly.
fn is_env_word(word: &str) -> bool {
    walker::is_run_word(word, families::ALL) || walker::is_attested_assignment_word(word)
}

/// Where the run of `env` and `NAME=value` words that opens `words` ends: at
/// the start of the first word after it, or at the end of the last word. `None`
/// when `words` does not open with one.
///
/// By words, because a quoted value is one word: `D='# shellcheck disable=SC2034'`
/// is an assignment whole, and the `shellcheck` inside it is not a command. A
/// pattern cannot hold that line — its alternation for the value backtracks into
/// the quotes as soon as the quoted form is not followed by a blank, which is
/// what happens at the end of a line or before a `;`, and the rewrite then edits
/// inside the literal (#3262).
fn env_run_end(words: &[Word<'_>]) -> Option<usize> {
    let (first, rest) = words.split_first()?;
    if !is_env_word(first.text) {
        return None;
    }
    Some(match rest.iter().find(|word| !is_env_word(word.text)) {
        Some(word) => word.start,
        None => words[words.len() - 1].end,
    })
}

/// Returns `None` if the command is unsupported or ignored (hook should pass through).
///
/// Handles compound commands (`&&`, `||`, `;`, `;;`, `;&`, `;;&`) by rewriting each segment independently.
/// For pipelines, preserves intermediate stages and only rewrites a pipeline-safe final stage,
/// then continues rewriting segments after subsequent `&&`/`||`/`;` operators.
/// Also peels user-configured transparent wrapper prefixes
/// (`[hooks].transparent_prefixes` in `config.toml`) before routing.
///
/// A transparent prefix is a wrapper command that doesn't change *what* is
/// being run, only *how* it's run — e.g. `docker exec mycontainer`,
/// `direnv exec .`, `poetry run`, or `bundle exec`. Peeling it lets the inner
/// command match a filter, and only that inner command is edited, so the
/// prefix stays as written. The built-in wrapper [`families`] are always
/// applied in addition to user-configured prefixes.
///
/// Matching is strict: a configured prefix `"foo bar"` matches a command whose
/// words start with `foo bar` (or that strictly equals it), not anything else.
/// Matching is literal, not pattern-based: configure the exact concrete prefix
/// you use.
///
/// What it says on stderr comes in this order: #508's `RTK_DISABLED` warning,
/// printed exactly when a walk of the rewrite stopped at the prefix and the
/// command was refused, or a quoted script that refused a command of its own
/// (`Decision::Disabled`) is the one the first walk reached or the one a
/// fall-through settled on, then the configuration's own
/// warnings, then whatever
/// the filter registry says about trust. Those are held back while the rewrite
/// runs ([`deferred::capture`]), since the first needs the rewrite's answer.
/// [`read_call`] serves `rtk discover`, which asks about commands from months
/// of history: it prints no `RTK_DISABLED` warning, and discover reads
/// `transparent_prefixes` without the refusals.
pub fn rewrite_command(
    cmd: &str,
    excluded: &[String],
    transparent_prefixes: &[String],
) -> Option<String> {
    let (answer, held) = deferred::capture(|| {
        let compiled = compile_exclude_patterns(excluded);
        let (normalized_prefixes, refused) = read_transparent_prefixes(transparent_prefixes);
        for warning in refused {
            deferred::warn(format_args!("{warning}"));
        }
        rewrite_line(cmd, &compiled, &normalized_prefixes)
    });
    if answer.disabled {
        eprintln!(
            "[rtk] warning: RTK_DISABLED=1 detected — skipping filter for this command. \
             Remove RTK_DISABLED=1 to restore token savings."
        );
    }
    for warning in held {
        eprintln!("{warning}");
    }
    answer.text
}

/// What the rewrite of a line answers: the rewritten text, if any, and
/// whether one of its commands was refused at `RTK_DISABLED=` (#345), which
/// #508 warns about: a walk that decided about it stopped there, or the
/// quoted script it first reached refused a command of its own
/// (`Decision::Disabled`).
#[derive(Default)]
struct Answer {
    text: Option<String>,
    disabled: bool,
}

/// The refusals every rewrite starts with, then the rewrite of the line, taking
/// already-compiled exclude patterns and already-normalized transparent prefixes.
fn rewrite_line(cmd: &str, compiled: &[ExcludePattern], normalized_prefixes: &[String]) -> Answer {
    // The pre-pass runs before the blanks at either end are left out, so
    // nothing it leaves sits in front of the command, where it would hide the
    // command from every rule (#1564). It joins a continuation with nothing
    // where bash does, so a `<<` or `$((` split across one is whole again for
    // the checks below (#3188 review).
    let Ok(normalized) = join_continuations(cmd) else {
        return Answer::default();
    };
    let line = CompoundLex::new(&normalized);
    if line.text.is_empty() {
        return Answer::default();
    }

    let mut rewriter = Rewriter::new(compiled, normalized_prefixes, 0);
    let text = rewrite_lex(&line, &read_lines(&line), &mut rewriter);
    Answer {
        text,
        disabled: rewriter.disabled,
    }
}

/// The rewrite of the lexed line `line`, read as `lines`: its edits are recorded in
/// `rewriter`, and the line they make comes back, if the rewrite acts on it.
fn rewrite_lex(
    line: &CompoundLex<'_>,
    lines: &Lines,
    rewriter: &mut Rewriter<'_>,
) -> Option<String> {
    match lines {
        Lines::Opaque | Lines::Refused => None,
        Lines::Whole => rewrite_single(line, rewriter),
        Lines::Units(units) => rewrite_multiline_block(line, units, rewriter),
    }
}

/// What the rewrite of one line carries from command to command: the
/// configuration it runs under, how many quoted shell wrappers deep the line
/// sits, the edits made so far, and whether a command was refused on
/// `RTK_DISABLED=` ([`Answer::disabled`]).
struct Rewriter<'c> {
    excluded: &'c [ExcludePattern],
    prefixes: &'c [String],
    shell_wrapper_depth: usize,
    edits: Vec<Edit>,
    disabled: bool,
    /// What a walk does at an `RTK_DISABLED=` run.
    at_bypass: AtBypass,
}

impl<'c> Rewriter<'c> {
    fn new(
        excluded: &'c [ExcludePattern],
        prefixes: &'c [String],
        shell_wrapper_depth: usize,
    ) -> Self {
        Self {
            excluded,
            prefixes,
            shell_wrapper_depth,
            edits: Vec::new(),
            disabled: false,
            at_bypass: AtBypass::Stop,
        }
    }

    /// The command in `line.tokens[range]`, rewritten in `context`: its edit,
    /// if any, is recorded, and so is a refusal on `RTK_DISABLED=`. Says
    /// whether it was rewritten.
    ///
    /// A command inside a compound command whose parts are command lists, in
    /// any of them, writes the compound's output, or reads its input: when a
    /// pipe joins the compound to another command, the command is left as
    /// written. `kept` says that for each token of the line
    /// ([`kept_across_lines`]).
    fn segment(
        &mut self,
        line: &Slice<'_, '_>,
        range: Range<usize>,
        context: RewriteContext,
        kept: &[bool],
    ) -> bool {
        if kept
            .get(range.clone())
            .is_some_and(|kept| kept.contains(&true))
        {
            return false;
        }
        let Some(slice) = Slice::new(line.text, &line.tokens[range]) else {
            return false;
        };
        let outcome = rewrite_segment(
            slice,
            self.excluded,
            self.prefixes,
            context,
            self.shell_wrapper_depth,
            self.at_bypass,
        );
        self.disabled |= outcome.disabled;
        match outcome.edit {
            Some(edit) => {
                self.edits.push(edit);
                true
            }
            None => false,
        }
    }

    /// The text the recorded edits make of `text`, if they make any change.
    fn apply(&self, text: &str) -> Option<String> {
        (!self.edits.is_empty())
            .then(|| apply_edits(text, &self.edits))
            .flatten()
    }
}

/// Whether `line` is one simple command that runs rtk: [`rtk_invocation`]
/// reads its words, and no unquoted `&&`, `||`, `;`, `|` or `&` joins another
/// command to it. A compound line that starts with `rtk`
/// (`rtk git add . && cargo test`) is not: its other commands get rewritten.
fn already_rtk(line: &Slice<'_, '_>) -> bool {
    let has_compound = line.tokens.iter().any(|token| match token.kind {
        TokenKind::Operator | TokenKind::Pipe(_) => true,
        TokenKind::Shellism => token.value == "&",
        _ => false,
    });
    !has_compound && rtk_invocation(&line.words()).is_some()
}

/// Rewrite one logical command line (no unquoted newlines). A line that
/// already runs through rtk comes back as it is.
fn rewrite_single(line: &CompoundLex<'_>, rewriter: &mut Rewriter<'_>) -> Option<String> {
    let whole = line.whole()?;
    if already_rtk(&whole) {
        return Some(line.text.to_string());
    }
    rewrite_compound(whole, rewriter);
    rewriter.apply(line.text)
}

/// Unquoted `(`/`)` or `{`/`}` that don't balance within the line: an array
/// literal (`arr=(one`), function body (`foo() {`), or group spans lines, so
/// the lines around it are not independent commands.
fn line_has_unbalanced_grouping(code: &str) -> bool {
    let mut paren = 0i32;
    let mut brace = 0i32;
    for c in QuoteScan::new(code).significant() {
        if c.in_single || c.in_double {
            continue;
        }
        match c.byte {
            b'(' => paren += 1,
            b')' => paren -= 1,
            b'{' => brace += 1,
            b'}' => brace -= 1,
            _ => {}
        }
        if paren < 0 || brace < 0 {
            return true;
        }
    }
    paren != 0 || brace != 0
}

/// Unquoted `[[` / `]]` words that don't balance within the line: bash allows
/// a conditional expression to span lines (`[[ -f a &&` / `-f b ]]`), so the
/// surrounding lines are not independent commands.
fn line_has_unbalanced_test_brackets(code: &str) -> bool {
    let bytes = code.as_bytes();
    let mut depth = 0i32;
    for c in QuoteScan::new(code).significant() {
        if c.in_single || c.in_double || !matches!(c.byte, b'[' | b']') {
            continue;
        }
        let i = c.index;
        let word_start = i == 0 || is_ifs(char::from(bytes[i - 1]));
        let word_end = bytes.get(i + 2).is_none_or(|&b| is_ifs(char::from(b)));
        if bytes.get(i + 1) == Some(&c.byte) && word_start && word_end {
            depth += if c.byte == b'[' { 1 } else { -1 };
            if depth < 0 {
                return true;
            }
        }
    }
    depth != 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineRole {
    Passive,
    Independent,
    ContinuesNext,
    Unsafe,
}

fn classify_line(line: &str) -> LineRole {
    // Comment text is not code: `git log | # keep pipeline` continues the
    // pipeline across the newline even though the line ends in comment text.
    let without = without_comments(line);
    let code = trim_ifs_end(&without);
    if code.is_empty() {
        return LineRole::Passive;
    }
    let first = split_ifs(code).next().unwrap_or("");
    // A line inside a loop, conditional, case arm, function body, group or
    // subshell is not an independent command, so the whole block passes
    // through untouched.
    if matches!(first, "(" | ")")
        || reserved_word(first).is_some_and(ReservedWord::delimits_command_list)
    {
        return LineRole::Unsafe;
    }
    const CONTINUATION_OPS: [&str; 4] = ["&&", "||", "|&", "|"];
    if CONTINUATION_OPS.iter().any(|op| code.starts_with(op))
        || code.starts_with("((")
        || code.ends_with("))")
        || line_has_unbalanced_grouping(code)
        || line_has_unbalanced_test_brackets(code)
    {
        return LineRole::Unsafe;
    }
    if CONTINUATION_OPS.iter().any(|op| code.ends_with(op)) {
        // An operator behind a trailing comment can't be joined textually: the
        // comment would take in the line joined after it.
        return if without.len() < line.len() {
            LineRole::Unsafe
        } else {
            LineRole::ContinuesNext
        };
    }
    LineRole::Independent
}

/// How the rewrite reads a line it has joined, and so how the report counts the commands
/// of a call.
enum Lines {
    /// A heredoc or an arithmetic `$((`: one text, never rewritten.
    Opaque,
    /// One list of commands: a line, or a block whose newlines are all in quotes.
    Whole,
    /// A block it does not read line by line: a newline in it is out of the reader's
    /// hands, or a line is not a command of its own. Nothing in it is rewritten.
    Refused,
    /// A block read line by line: the token range of each unit, a line with the lines a
    /// trailing operator joins to it. A blank or comment-only line is no unit.
    Units(Vec<Range<usize>>),
}

fn read_lines(line: &CompoundLex<'_>) -> Lines {
    // Lexer-based for `<<`; string-based for `$((` (lexer splits it across tokens).
    if line.has_heredoc() || line.text.contains("$((") {
        Lines::Opaque
    } else if line.text.contains('\n') {
        block_lines(line)
    } else {
        Lines::Whole
    }
}

/// Rewrite each line of a multi-line block independently (issue #1243), as
/// [`block_lines`] reads it. Blank lines and indentation stay as written.
///
/// A compound command that one line opens and a later one closes holds the
/// lines between as part of its lists: when a pipe joins it to another
/// command, before its opening word or after its closing one, the commands
/// on all of those lines are left as written, as on one line
/// ([`Rewriter::segment`]).
///
/// If a block is refused, it passes through untouched: rewriting (or prefixing) it would
/// act on lines no permission verdict was computed for. Passthrough hands the original
/// command to the agent's native permission handling instead. A quoted newline beside a
/// real one (a multi-line commit message and another line) lands here too; forgoing that
/// rewrite is the safe trade.
fn rewrite_multiline_block(
    block: &CompoundLex<'_>,
    units: &[Range<usize>],
    rewriter: &mut Rewriter<'_>,
) -> Option<String> {
    let cmd = block.text;
    let tokens = &block.tokens;

    // Each unit is read first: a compound command it opens or closes may span others.
    let mut reads: Vec<(Range<usize>, LineRead)> = Vec::new();
    for unit in units {
        if let Some(slice) = Slice::new(cmd, &tokens[unit.clone()])
            && !already_rtk(&slice)
        {
            reads.push((unit.clone(), LineRead::new(&slice)));
        }
    }

    let kept = kept_across_lines(tokens.len(), &reads);
    for (unit, read) in &reads {
        if let Some(slice) = Slice::new(cmd, &tokens[unit.clone()]) {
            rewrite_read(slice, read, &kept[unit.clone()], rewriter);
        }
    }
    rewriter.apply(cmd)
}

/// How a block of several lines reads. Split points are the newline tokens the
/// quote-aware lexer emits, so a newline inside a quoted string (e.g. a multi-line
/// commit message) never becomes a boundary. Lines continued by a trailing
/// `&&`/`||`/`|`/`|&` are one unit, the newlines and blank lines inside it kept as
/// written; any line [`classify_line`] marks unsafe refuses the whole block. A line ends
/// at its `\n` only: the `\r` of a CRLF is the last byte of the line's last word, as bash
/// reads it.
fn block_lines(block: &CompoundLex<'_>) -> Lines {
    let cmd = block.text;
    let tokens = &block.tokens;
    let newlines: Vec<usize> = tokens
        .iter()
        .enumerate()
        .filter(|(_, tok)| tok.kind == TokenKind::Newline)
        .map(|(i, _)| i)
        .collect();

    // The lexer emits a `Newline` for each `\n` it reads as syntax, so a
    // difference in count is a newline swallowed by quote state or an escape.
    let raw_breaks = cmd.bytes().filter(|&b| b == b'\n').count();
    if raw_breaks != newlines.len() {
        // Every newline swallowed by quote state with quotes balanced at EOF
        // is one logical command (a multi-line commit message), not a hidden
        // extra line; rewrite it whole, as develop always did (#3319 fuzz).
        return if newlines.is_empty() && quotes_balanced(cmd) {
            Lines::Whole
        } else {
            Lines::Refused
        };
    }
    // A newline inside a substitution, a backquoted one included, belongs to the command
    // that substitution runs: the lines around it are no commands of their own.
    let mut substitution = SubstitutionDepth::with_backquotes();
    if tokens.iter().any(|tok| {
        substitution.absorbs(cmd, tok);
        tok.kind == TokenKind::Newline && substitution.is_inside()
    }) {
        return Lines::Refused;
    }

    // Each line is the run of tokens between the newlines around it.
    let lines: Vec<Range<usize>> = once(0)
        .chain(newlines.iter().map(|&i| i + 1))
        .zip(newlines.iter().copied().chain(once(tokens.len())))
        .map(|(from, to)| from..to)
        .collect();
    let line_text = |line: &Range<usize>| {
        if line.is_empty() {
            ""
        } else {
            &cmd[tokens[line.start].offset..tokens[line.end - 1].end()]
        }
    };

    let roles: Vec<LineRole> = lines
        .iter()
        .map(|line| classify_line(trim_ifs(line_text(line))))
        .collect();
    if roles.contains(&LineRole::Unsafe) {
        return Lines::Refused;
    }

    let mut units = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if roles[i] == LineRole::Passive {
            i += 1;
            continue;
        }

        let mut end = i;
        while roles[end] == LineRole::ContinuesNext {
            let mut next = end + 1;
            while next < lines.len() && trim_ifs(line_text(&lines[next])).is_empty() {
                next += 1;
            }
            if next >= lines.len() {
                break;
            }
            if roles[next] == LineRole::Passive {
                // Comment line inside a continuation: joined textually, the comment
                // would take in the lines after it (#3188 review).
                return Lines::Refused;
            }
            end = next;
        }

        let range = lines[i].start..lines[end].end;
        if let Some((first, last)) = content_bounds(&tokens[range.clone()]) {
            units.push(range.start + first..range.start + last + 1);
        }
        i = end + 1;
    }
    Lines::Units(units)
}

/// For each of the `len` tokens of a line or a block, whether it sits in a
/// compound command that is a pipeline's stage, from the opening word to the
/// closing one, given each of its `units` (their token ranges; a line is one)
/// and how it reads: such a compound writes its output into a pipe, or reads
/// its input from one, and a command in any of its lists (a `case` arm's
/// included) is left as written. A pipeline inside one of its lists is no
/// reason: it is read like any other. A compound command a unit leaves open
/// is closed by the first unit after it that closes one it did not open, as
/// bash pairs them; one left open at the end, or closed with none open,
/// counts as joined by a pipe when any unit holds one.
fn kept_across_lines(len: usize, units: &[(Range<usize>, LineRead)]) -> Vec<bool> {
    let piped = units.iter().any(|(_, read)| read.piped);
    // How many marked spans open, less how many close, at each token.
    let mut opens = vec![0i32; len + 1];
    let mut mark = |from: usize, to: usize, joined: bool| {
        if joined {
            opens[from] += 1;
            opens[to] -= 1;
        }
    };
    // The compound commands left open so far: where each opens, in the
    // block, and whether a pipe comes before it.
    let mut open: Vec<(usize, bool)> = Vec::new();
    for (unit, read) in units {
        let at = |i: usize| unit.start + i;
        for span in &read.compounds {
            match (span.open, span.close) {
                (Some(o), Some(c)) => mark(at(o), at(c), span.piped),
                (None, Some(c)) => match open.pop() {
                    Some((o, before)) => mark(o, at(c), before || span.piped),
                    None => mark(0, at(c), span.piped || piped),
                },
                (Some(o), None) => open.push((at(o), span.piped)),
                (None, None) => {}
            }
        }
    }
    for (o, before) in open {
        mark(o, len, before || piped);
    }
    opens[..len]
        .iter()
        .scan(0, |open, change| {
            *open += change;
            Some(*open > 0)
        })
        .collect()
}

/// One command the walk cut ([`cut_line`]), as positions in its line's tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Part {
    /// Its tokens, blanks around them included. They may be nothing but blanks, which
    /// [`Slice::new`] reads as no command.
    range: Range<usize>,
    /// It is a pipeline's stage that stands right behind a subshell's `)`, where bash reads
    /// no command and the rewrite leaves it as written. [`cut_line`] cuts no
    /// [`Cut::Command`] there.
    after_subshell: bool,
}

impl Part {
    fn new(range: Range<usize>, after_subshell: bool) -> Self {
        Self {
            range,
            after_subshell,
        }
    }
}

/// Where a pipeline's stages are, as the walk ([`cut_line`]) passed them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PipelineAnalysis {
    /// Each stage, in order. A group a stage after the first opens is cut into its
    /// commands, which all read the pipe, as [`cut_line`] cuts them.
    stages: Vec<Part>,
    /// Where the pipeline ends: at the operator or background `&` that follows it, or at
    /// the end of the line.
    end: usize,
    /// Where the last stage starts, when every stage holds a command and no
    /// `|&` joins two of them.
    final_stage_start: Option<usize>,
    all_consumers_safe: bool,
}

/// A pipeline the walk is inside: the stages it has passed.
struct PipelineWalk {
    stages: Vec<Part>,
    stage_start: usize,
    /// A `|&` joins two stages.
    stderr_piped: bool,
    /// A stage after the first redirects to a file.
    redirects_to_a_file: bool,
    /// The groups the stages after the first have opened and not closed, innermost last.
    groups: Vec<Group>,
    /// The stage the walk is in stands right behind a subshell's `)`.
    after_subshell: bool,
}

/// A group a pipeline's stage after the first opens.
#[derive(Clone, Copy)]
enum Group {
    /// A subshell, which a `)` closes.
    Subshell,
    /// A `{ }` group or a compound a reserved word opens, which the word at this position
    /// closes, when the line holds it.
    Compound(Option<usize>),
}

impl PipelineWalk {
    /// A pipeline whose first stage the walk has passed, at the first `|` (`pipe`).
    fn begin(first: Part, pipe: usize, kind: PipeKind) -> Self {
        Self {
            stages: vec![first],
            stage_start: pipe + 1,
            stderr_piped: kind == PipeKind::StdoutAndStderr,
            redirects_to_a_file: false,
            groups: Vec::new(),
            after_subshell: false,
        }
    }

    /// A `|` at `pipe` ends the stage the walk is in.
    fn pipe(&mut self, pipe: usize, kind: PipeKind) {
        self.cut(pipe);
        self.stderr_piped |= kind == PipeKind::StdoutAndStderr;
    }

    /// The token at `at` ends the stage the walk is in, or the command of a group it is
    /// in, and the next starts after it.
    fn cut(&mut self, at: usize) {
        self.end_stage(at);
        self.stage_start = at + 1;
    }

    /// The token at `at`, inside a group, ends the command the walk is in, and the next
    /// starts after it. A command of nothing but blanks, such as what lies between a `case`
    /// pattern's words, is none: it makes no stage.
    fn cut_in_group(&mut self, at: usize, tokens: &[Token<'_>]) {
        if tokens[self.stage_start..at]
            .iter()
            .all(|tok| tok.is_blank())
        {
            self.stage_start = at + 1;
            self.after_subshell = false;
        } else {
            self.cut(at);
        }
    }

    fn in_group(&self) -> bool {
        !self.groups.is_empty()
    }

    /// A `(` at `at` opens a subshell, which ends what stands before it.
    fn open_subshell(&mut self, at: usize) {
        self.cut(at);
        self.groups.push(Group::Subshell);
    }

    /// Whether the word at `at` opens one of `compounds`: a `{` group, or a `while`, `for`,
    /// `if`, `case` or other compound a reserved word opens, which the word at its `close`
    /// closes. As anywhere, the word belongs to the command it stands in front of.
    fn open_compound(&mut self, at: usize, compounds: &[CompoundSpan]) -> bool {
        let Some(span) = compounds.iter().find(|span| span.open == Some(at)) else {
            return false;
        };
        self.groups.push(Group::Compound(span.close));
        true
    }

    /// Whether `tok`, at `at`, closes the innermost group the walk is in, which it then
    /// leaves. What follows a subshell's `)` is no command.
    fn close_group(&mut self, at: usize, tok: &Token<'_>) -> bool {
        match self.groups.last() {
            Some(Group::Subshell) if tok.value == ")" => {
                self.cut(at);
                self.after_subshell = true;
            }
            Some(Group::Compound(close)) if *close == Some(at) => {}
            _ => return false,
        }
        self.groups.pop();
        true
    }

    fn end_stage(&mut self, end: usize) {
        let after_subshell = std::mem::take(&mut self.after_subshell);
        self.stages
            .push(Part::new(self.stage_start..end, after_subshell));
    }

    /// The pipeline, ended at `end`.
    fn finish(mut self, line: &Slice<'_, '_>, end: usize) -> PipelineAnalysis {
        self.end_stage(end);
        // A stage ends where its last word does, which keeps an escaped blank:
        // `head\ ` is the program `head␠`, not a safe consumer.
        let stage = |part: &Part| Slice::new(line.text, &line.tokens[part.range.clone()]);
        let has_supported_structure =
            !self.stderr_piped && self.stages.iter().all(|part| stage(part).is_some());
        let consumers_safe = !self.redirects_to_a_file
            && self.stages[1..]
                .iter()
                .all(|part| stage(part).is_some_and(|stage| is_safe_pipe_consumer(&stage)));
        PipelineAnalysis {
            final_stage_start: has_supported_structure
                .then(|| self.stages.last().map_or(end, |last| last.range.start)),
            all_consumers_safe: has_supported_structure && consumers_safe,
            stages: self.stages,
            end,
        }
    }
}

/// The edit a pipeline gets: its last stage's, when that stage is safe to
/// rewrite; else, when every later stage only displays what it reads, its
/// first stage's (#3171).
fn rewrite_pipeline(
    line: &Slice<'_, '_>,
    analysis: &PipelineAnalysis,
    kept: &[bool],
    rewriter: &mut Rewriter<'_>,
) {
    let rewritten = analysis.final_stage_start.is_some_and(|start| {
        rewriter.segment(
            line,
            start..analysis.end,
            RewriteContext::PipelineFinal,
            kept,
        )
    });
    if !rewritten && analysis.all_consumers_safe {
        rewriter.segment(
            line,
            analysis.stages[0].range.clone(),
            RewriteContext::PipelineProducer,
            kept,
        );
    }
}

/// Rewrites each command of `line`, recording one edit per rewritten command
/// in `rewriter`. Third of three compound-command segmenters — see the
/// comparison table on [`split_for_permissions`]. Less conservative than that
/// gate: a redirect stays part of its command rather than truncating it. It
/// also reads bash's grammar through [`read_grammar`]: a `[[ … ]]` expression
/// is part of the one command `[[` starts, word text (an extglob group, an
/// array literal, a `${ }`) part of the command its word belongs to, and a
/// `case` pattern belongs to no command.
///
/// The blanks and operators between two commands belong to no edit, so they
/// are emitted as written: an operator's own spacing is nobody's to normalise,
/// which is what keeps `echo 1;;esac` and `a  &&  b` intact.
///
/// A word behind a subshell's closing `)` in the same simple command, glued
/// to it or not, is not a command bash reads there (a subshell is followed by
/// a separator or a redirect), and putting `rtk` in front of it would only
/// move the error: that command is left as written. A `case` pattern's `)`
/// is not one, since an arm's command may follow it directly.
///
/// A command inside a compound command that a pipe joins to another
/// command is left as written ([`Rewriter::segment`]).
///
/// [`read_grammar`]: crate::core::cmdline::lexer::read_grammar
fn rewrite_compound(line: Slice<'_, '_>, rewriter: &mut Rewriter<'_>) {
    let len = line.tokens.len();
    let units = [(0..len, LineRead::new(&line))];
    let kept = kept_across_lines(len, &units);
    rewrite_read(line, &units[0].1, &kept, rewriter);
}

/// A line of commands as the rewrite reads it once: how bash reads each
/// token, its compound commands whose parts are command lists
/// ([`read_nesting`]), and whether it holds a pipe.
struct LineRead {
    readings: Vec<Reading>,
    compounds: Vec<CompoundSpan>,
    piped: bool,
}

impl LineRead {
    fn new(line: &Slice<'_, '_>) -> Self {
        let Nesting {
            readings,
            compounds,
        } = read_nesting(line.text, line.tokens);
        // A `case` pattern's `|` and a `[[ ]]` regex's belong to no pipeline.
        let piped = line.tokens.iter().zip(&readings).any(|(tok, reading)| {
            matches!(reading, Reading::Commands | Reading::WordText)
                && matches!(tok.kind, TokenKind::Pipe(_))
        });
        Self {
            readings,
            compounds,
            piped,
        }
    }

    /// Whether the rewrite leaves the whole line as written: one that pipes
    /// and holds a bracket. A `case` pattern's `|` and brackets, and a
    /// `[[ ]]` regex's, belong to no pipeline. Word text's count here, as
    /// they do for the permission gate's segmenter, so a line holding them
    /// next to a pipe is left as written.
    fn left_whole(&self, tokens: &[Token<'_>]) -> bool {
        self.piped
            && tokens
                .iter()
                .zip(&self.readings)
                .filter(|(_, reading)| matches!(reading, Reading::Commands | Reading::WordText))
                .any(|(tok, _)| {
                    tok.kind == TokenKind::Shellism && matches!(tok.value, "(" | ")" | "{" | "}")
                })
    }
}

/// One command of a line, or one pipeline of them, as the rewrite cuts the line.
enum Cut {
    /// A command between two separators.
    Command(Part),
    /// A pipeline and where its stages are. The rewrite takes its last stage, or else its
    /// first, and never one in the middle.
    Pipeline(PipelineAnalysis),
}

/// Where the rewrite cuts `line`, which `read` has read: at an operator, a background `&`,
/// a subshell's bracket and a `case` pattern, past function definitions and substitutions
/// (a backquoted one included), and across the stages of a pipeline, which ends at the
/// next operator, the `)` of a subshell it stands in, or the end of the line. A group a
/// stage after the first opens is cut into the commands it holds, all of them stages that
/// read the pipe, and the pipeline goes on past it. The one walk both the rewrite and the
/// report's commands read; the rewrite leaves a line with a pipe and a bracket as written
/// ([`LineRead::left_whole`]), so it never asks for the cut of such a line.
///
/// A range of a cut may hold nothing but blanks, which [`Slice::new`] reads as no command.
fn cut_line(line: &Slice<'_, '_>, read: &LineRead) -> Vec<Cut> {
    let tokens = line.tokens;
    let readings = &read.readings;
    let mut cuts = Vec::new();

    // Where the last subshell's closing `)` ended, as a token index. What stands right
    // behind it is no command: bash reads none there, and the rewrite leaves it as written.
    let mut subshell_end = None;
    let mut open_subshells = 0usize;
    let command = |cuts: &mut Vec<Cut>, range: Range<usize>, subshell_end: Option<usize>| {
        if subshell_end != Some(range.start) {
            cuts.push(Cut::Command(Part::new(range, false)));
        }
    };
    let mut seg_start = 0;
    // A backquote runs a command in service of the outer one, as `$( )` does.
    let mut substitution = SubstitutionDepth::with_backquotes();
    // The pipeline the walk is in: its tokens are read for its stages alone, up to the
    // operator or `&` that ends it.
    let mut pipeline: Option<PipelineWalk> = None;

    for (i, tok) in tokens.iter().enumerate() {
        // A blank ends nothing here: a newline that reaches this loop follows
        // an operator that joined two lines, so it only separates words.
        if i < seg_start || tok.is_blank() {
            continue;
        }
        match readings[i] {
            // A `case` pattern runs nothing, so it belongs to no command: what
            // precedes it ends, and the arm's commands start after its `)`, in a
            // `case` a pipeline's stage opens too.
            Reading::Pattern => {
                match &mut pipeline {
                    None => {
                        command(&mut cuts, seg_start..i, subshell_end);
                        seg_start = i + 1;
                    }
                    Some(walk) if walk.in_group() => walk.cut_in_group(i, tokens),
                    Some(_) => {}
                }
                continue;
            }
            Reading::Commands => {}
            // A `[[ ]]` expression is part of the command `[[` starts, and
            // word text part of the command its word belongs to: nothing
            // inside either ends that command.
            _ => continue,
        }
        // `$( )`, `<( )` and `>( )` all run a command in service of the outer
        // one — as text it is built from, or as a file it reads. Filtering that
        // output would change what the outer command parses rather than what
        // reaches anyone, so nothing inside one is a boundary and nothing
        // inside one is rewritten.
        if substitution.absorbs(line.text, tok) || substitution.is_inside() {
            continue;
        }
        if let Some(walk) = &mut pipeline {
            // An operator or a background `&` ends a list of commands.
            let ends_list = tok.kind == TokenKind::Operator
                || (tok.kind == TokenKind::Shellism && tok.value == "&");
            match tok.kind {
                TokenKind::Pipe(kind) => {
                    walk.pipe(i, kind);
                    continue;
                }
                TokenKind::Redirect => {
                    walk.redirects_to_a_file |= redirect_has_file_target(tokens, i);
                    continue;
                }
                // A group a stage opens holds commands that all read the pipe: they are
                // cut as any list of commands is, and the pipeline goes on past the group.
                TokenKind::Shellism if tok.value == "(" => {
                    walk.open_subshell(i);
                    continue;
                }
                _ if walk.open_compound(i, &read.compounds) => continue,
                _ if walk.close_group(i, tok) => continue,
                _ if ends_list && walk.in_group() => {
                    walk.cut_in_group(i, tokens);
                    continue;
                }
                // These end the pipeline, and are read as any other boundary, as is the
                // `)` of a subshell the pipeline stands in.
                _ if ends_list || (tok.kind == TokenKind::Shellism && tok.value == ")") => {}
                _ => continue,
            }
        }
        if let Some(walk) = pipeline.take() {
            cuts.push(Cut::Pipeline(walk.finish(line, i)));
            seg_start = i;
        }
        // `ls() { …; }` names a function, so the word before the pair runs
        // nothing: it stays as written, and the body is read as usual.
        if let Some(closer) = function_definition_closer(tokens, i) {
            seg_start = closer + 1;
            continue;
        }
        let boundary = match tok.kind {
            TokenKind::Operator => true,
            TokenKind::Pipe(kind) => {
                let first = Part::new(seg_start..i, subshell_end == Some(seg_start));
                pipeline = Some(PipelineWalk::begin(first, i, kind));
                continue;
            }
            TokenKind::Shellism => matches!(tok.value, "&" | "(" | ")"),
            _ => false,
        };
        if boundary {
            command(&mut cuts, seg_start..i, subshell_end);
            seg_start = i + 1;
            if tok.value == "(" {
                open_subshells += 1;
            } else if tok.value == ")" && open_subshells > 0 {
                open_subshells -= 1;
                subshell_end = Some(seg_start);
            }
        }
    }

    match pipeline {
        Some(walk) => cuts.push(Cut::Pipeline(walk.finish(line, tokens.len()))),
        None => command(&mut cuts, seg_start..tokens.len(), subshell_end),
    }
    cuts
}

/// [`rewrite_compound`] for a line already read, with the tokens where a
/// command is left as written.
fn rewrite_read(line: Slice<'_, '_>, read: &LineRead, kept: &[bool], rewriter: &mut Rewriter<'_>) {
    if read.left_whole(line.tokens) {
        return;
    }
    for cut in cut_line(&line, read) {
        match cut {
            Cut::Command(part) => {
                rewriter.segment(&line, part.range, RewriteContext::Normal, kept);
            }
            Cut::Pipeline(analysis) => rewrite_pipeline(&line, &analysis, kept, rewriter),
        }
    }
}

fn rewrite_line_range(cmd: &str) -> Option<String> {
    for re in [&*HEAD_N, &*HEAD_LINES, &*HEAD_N_SPACE, &*HEAD_LINES_SPACE] {
        if let Some(caps) = re.captures(cmd) {
            let n = caps.get(1)?.as_str();
            let file = caps.get(2)?.as_str();
            if is_single_file_operand(file) {
                return Some(format!("rtk read {} --head-lines {}", file, n));
            }
            return None;
        }
    }
    if let Some(caps) = HEAD_BARE.captures(cmd) {
        let file = caps.get(1)?.as_str();
        if is_single_file_operand(file) {
            return Some(format!("rtk read {} --head-lines 10", file));
        }
    }
    if cmd.starts_with("head") {
        return None;
    }
    for re in [
        &*TAIL_N,
        &*TAIL_N_SPACE,
        &*TAIL_LINES_EQ,
        &*TAIL_LINES_SPACE,
    ] {
        if let Some(caps) = re.captures(cmd) {
            let n = caps.get(1)?.as_str();
            let file = caps.get(2)?.as_str();
            if is_single_file_operand(file) {
                return Some(format!("rtk read {} --tail-lines {}", file, n));
            }
            return None;
        }
    }
    None
}

struct SafePipeConsumer {
    name: &'static str,
    unsafe_flags: &'static [&'static str],
    unsafe_flag_chars: &'static [char],
}

const SAFE_PIPE_CONSUMERS: &[SafePipeConsumer] = &[
    SafePipeConsumer {
        name: "cat",
        unsafe_flags: &[],
        unsafe_flag_chars: &[],
    },
    SafePipeConsumer {
        name: "head",
        unsafe_flags: &[],
        unsafe_flag_chars: &[],
    },
    // #3171: only non-following tail is display-only
    SafePipeConsumer {
        name: "tail",
        unsafe_flags: &["--follow"],
        unsafe_flag_chars: &['f', 'F'],
    },
];

fn arg_matches_unsafe_flag(consumer: &SafePipeConsumer, arg: &str) -> bool {
    if let Some(rest) = arg.strip_prefix("--") {
        let name = rest.split_once('=').map_or(rest, |(name, _)| name);
        return !name.is_empty()
            && consumer.unsafe_flags.iter().any(|flag| {
                flag.strip_prefix("--")
                    .is_some_and(|full| full.starts_with(name))
            });
    }
    arg.strip_prefix('-').is_some_and(|rest| {
        rest.chars()
            .any(|c| consumer.unsafe_flag_chars.contains(&c))
    })
}

fn is_safe_pipe_consumer(stage: &Slice<'_, '_>) -> bool {
    let words = stage.argv();
    let mut words = words.iter();
    let Some(head) = words.next() else {
        return false;
    };
    let Some(consumer) = SAFE_PIPE_CONSUMERS.iter().find(|c| c.name == head.as_str()) else {
        return false;
    };
    !words.any(|arg| arg_matches_unsafe_flag(consumer, arg))
}

/// How many layers a walk unwraps before giving up. A command nesting this
/// many transparent prefixes is either pathological or an attempt to make the
/// rewriter spend unbounded time on it.
const MAX_PREFIX_DEPTH: usize = 10;

/// A wrapper's script may be rewritten, but a script inside that script may not.
const MAX_SHELL_WRAPPER_DEPTH: usize = 1;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RewriteContext {
    Normal,
    PipelineFinal,
    PipelineProducer,
}

impl RewriteContext {
    /// Where a command rewritten in this context starts. Every stage of a
    /// pipeline starts its own simple command, but only its first is where a
    /// pipeline starts, which is where bash reads `time` as its reserved
    /// word.
    fn position(self) -> Position {
        match self {
            RewriteContext::PipelineFinal => Position::STAGE,
            RewriteContext::Normal | RewriteContext::PipelineProducer => Position::START,
        }
    }
}

/// Checks whether grep or rg reads patterns from a file, given its argv.
fn search_uses_pattern_file(argv: &[String]) -> bool {
    argv.iter()
        .skip(1)
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| {
            arg == "--file"
                || arg.starts_with("--file=")
                || arg
                    .strip_prefix('-')
                    .filter(|flags| !flags.starts_with('-'))
                    .is_some_and(|flags| flags.contains('f'))
        })
}

/// `argv` gives the command's argv, and is only called for grep and rg.
fn pipeline_command_is_safe<'w>(rtk_cmd: &str, argv: impl FnOnce() -> &'w [String]) -> bool {
    !matches!(rtk_cmd, "rtk grep" | "rtk rg") || !search_uses_pattern_file(argv())
}

/// A folded file list (`-l`/`-L`/`--files`) carries its shared prefix in a header line, so a
/// display consumer that keeps only some lines (`tail`) would return tails with no prefix.
/// A folded `git ls-tree` path list puts many paths on one line, so `head -5` or `cat` would
/// no longer see git's lines either.
/// `argv` gives the command's argv, and is only called for grep and rg.
fn producer_output_is_line_faithful<'w>(
    rtk_cmd: &str,
    cmd: &str,
    argv: impl FnOnce() -> &'w [String],
) -> bool {
    let engine = match rtk_cmd {
        "rtk grep" => Engine::Grep,
        "rtk rg" => Engine::Rg,
        "rtk git" => return !git_ls_tree_folds(cmd),
        _ => return true,
    };
    !is_bare_file_list(engine, argv().get(1..).unwrap_or_default())
}

/// True when `cmd` is a `git ls-tree` whose arguments rtk folds, using the classifier's
/// git global-option pattern.
fn git_ls_tree_folds(cmd: &str) -> bool {
    let Some((_, args)) = cmd.split_once(char::is_whitespace) else {
        return false;
    };
    let normalized = GIT_GLOBAL_OPT.replace(args.trim_start(), "");
    let words = shell_split(&normalized);
    if words.first().map(String::as_str) != Some("ls-tree") {
        return false;
    }
    crate::cmds::git::git_cmd::ls_tree_folds(&words[1..])
}

pub(crate) enum ExcludePattern {
    Regex(Regex),
    Prefix(String),
}

pub(crate) fn compile_exclude_patterns(patterns: &[String]) -> Vec<ExcludePattern> {
    patterns
        .iter()
        .filter_map(|pattern| {
            let trimmed = pattern.trim();
            if trimmed.is_empty() || trimmed == "^" {
                deferred::warn(format_args!(
                    "[rtk] warning: ignoring trivial exclude_commands pattern '{}'",
                    pattern
                ));
                return None;
            }
            let anchored = if trimmed.starts_with('^') {
                trimmed.to_string()
            } else {
                format!(r"^{}($|[ \t\n])", regex::escape(trimmed))
            };
            Some(match Regex::new(&anchored) {
                Ok(re) => ExcludePattern::Regex(re),
                Err(e) => {
                    deferred::warn(format_args!(
                        "[rtk] warning: invalid exclude_commands pattern '{}': {}",
                        pattern, e
                    ));
                    ExcludePattern::Prefix(trimmed.to_string())
                }
            })
        })
        .collect()
}

pub(crate) use super::families::user::{normalize_transparent_prefixes, read_transparent_prefixes};

/// Rewrite the portable commands inside an exact quoted `sh|bash|zsh|fish -c`
/// script, leaving the wrapper's own bytes — shell path, quote delimiters,
/// spacing, suffix arguments, redirects — untouched. Refs: #2767.
fn rewrite_shell_wrapper(
    command: &str,
    excluded: &[ExcludePattern],
    transparent_prefixes: &[String],
    shell_wrapper_depth: usize,
) -> Option<(Option<String>, bool)> {
    let wrapper = parse_shell_wrapper(command)?;
    // The shell the wrapper starts joins the continuations a single-quoted
    // script carries, which the line around it kept as written.
    let script = join_continuations(wrapper.script(command)?).ok()?;
    let script = script.as_ref();
    if script.contains(['\n', '\r']) {
        return None;
    }
    let tokens = tokenize(script);
    if tokens_have_heredoc(&tokens)
        || script.contains("$((")
        // The wrapper names the shell, so the script is checked under that
        // shell's grammar: fish's `(cmd)` substitution and `and`/`or`/`end`
        // control flow defer here, where bash's subshells and keywords do not.
        || contains_unattestable_construct_in(script, wrapper.dialect())
    {
        return None;
    }

    let mut rewriter = Rewriter::new(excluded, transparent_prefixes, shell_wrapper_depth + 1);
    rewrite_compound(Slice::new(script, &tokens)?, &mut rewriter);
    let rewritten = rewriter
        .apply(script)
        .and_then(|applied| wrapper.replace_script(command, &applied));
    Some((rewritten, rewriter.disabled))
}

/// Every position in `seg` where the rewrite would try a quoted shell wrapper:
/// the segment itself, then the start of each command the rewrite's walk of
/// it reaches, whether the segment opens a pipeline or is a later stage of
/// one, and every fall-through search behind that. The permission gate
/// checks these, so a wrapper a rewrite can reach is never auto-allowed on the
/// outer rule, and a shell name that is merely an argument (`grep -rn bash -c
/// src`) is never a wrapper. Where a pipeline starts, that is more than the
/// rewrite tries (`time -v bash -c '…'` runs a command named `-v` there),
/// which can only make the gate stricter.
pub(crate) fn shell_wrapper_positions<'a>(
    seg: &'a str,
    normalized_transparent_prefixes: &[String],
) -> Vec<&'a str> {
    let lex = CompoundLex::new(seg);
    let Some(whole) = lex.whole() else {
        return Vec::new();
    };
    let words = whole.words();
    let line = whole.line(&words);
    let text = whole.text;
    let mut positions = vec![whole.as_str()];
    // A segment is handed over without the pipeline it stood in, and the
    // rewrite walks a later stage from `Position::STAGE`, where `time` is a
    // program with options of its own: every place either walk reaches.
    for start in [Position::START, Position::STAGE] {
        let walk = Walk::run(
            &line,
            normalized_transparent_prefixes,
            0,
            start,
            0,
            AtBypass::Stop,
        );
        let mut search = Search::new(
            &line,
            &[],
            normalized_transparent_prefixes,
            RewriteContext::Normal,
            0,
            AtBypass::Stop,
        );
        search.reached = Some(walk.command().into_iter().collect());
        search.fall_back(walk.layers);
        for word in search.reached.unwrap_or_default() {
            if let Some(cmd) = command_from(&line, word)
                && let position = &text[cmd.start()..cmd.end()]
                && !positions.contains(&position)
            {
                positions.push(position);
            }
        }
    }
    positions
}

/// The command `line` runs from the word at `word` to its end.
fn command_from<'a>(line: &Line<'a>, word: usize) -> Option<Slice<'a, 'a>> {
    let start = line.words.get(word)?.start;
    let from = line.tokens.partition_point(|tok| tok.offset < start);
    Slice::new(line.text, &line.tokens[from..])
}

#[cfg(feature = "engine")]
pub(crate) fn chain_mentions_excluded(cmd: &str, excluded: &[String]) -> bool {
    use crate::core::cmdline::lexer::split_on_operators;
    let compiled = compile_exclude_patterns(excluded);
    split_on_operators(cmd).iter().any(|segment| {
        let segment = segment.trim();
        let words: String = segment
            .chars()
            .map(|c| match c {
                '\'' | '"' | '`' | '(' | ')' | '{' | '}' => ' ',
                other => other,
            })
            .collect();
        is_excluded(segment, &compiled)
            || words
                .char_indices()
                .filter(|&(i, c)| {
                    !c.is_whitespace()
                        && (i == 0 || words[..i].ends_with(|p: char| p.is_whitespace() || p == '/'))
                })
                .any(|(i, _)| is_excluded(&words[i..], &compiled))
    })
}

fn is_excluded(cmd: &str, excluded: &[ExcludePattern]) -> bool {
    excluded.iter().any(|pat| match pat {
        ExcludePattern::Regex(re) => re.is_match(cmd),
        ExcludePattern::Prefix(prefix) => cmd.starts_with(prefix.as_str()),
    })
}

/// Whether every command on `cmd`, as far as it reads, is one the user opted out of,
/// through an `RTK_DISABLED=` prefix or `exclude_commands`.
pub(crate) fn line_opts_out(cmd: &str, excluded: &[String]) -> bool {
    line_opts_out_at(cmd, &compile_exclude_patterns(excluded), 0)
}

fn line_opts_out_at(cmd: &str, excluded: &[ExcludePattern], depth: usize) -> bool {
    if depth >= MAX_PREFIX_DEPTH {
        return false;
    }
    // Every reading has to agree: what reads as a comment on one may be a command. A
    // comment read as code is a `:`, which runs nothing.
    let joined = join_continuations(cmd);
    crate::core::cmdline::lexer::every_reading(&joined)
        .iter()
        .all(|reading| {
            let segments = crate::core::cmdline::lexer::split_for_permissions(reading);
            let commands: Vec<_> = segments
                .iter()
                .filter(|segment| !segment.starts_with(':'))
                .collect();
            !commands.is_empty()
                && commands.iter().all(|segment| {
                    let (env_prefix, command) = split_env_prefix(segment);
                    !command.is_empty()
                        && (prefix_contains_rtk_disabled(env_prefix)
                            || is_excluded(command, excluded)
                            || parse_shell_wrapper(command)
                                .and_then(|wrapper| wrapper.script(command).map(str::to_string))
                                .is_some_and(|script| {
                                    line_opts_out_at(&script, excluded, depth + 1)
                                }))
                })
        })
}

/// Whether `cmd` is a quoted shell wrapper whose script runs a command the
/// user opted out of, through an `RTK_DISABLED=` prefix or `exclude_commands`,
/// each of its commands walked as the rewrite walks one. A routable wrapper
/// must not fall through to its own filter then, since that filter would see
/// the opted-out command's output anyway. A quoted shell inside the script is
/// read too, up to `MAX_PREFIX_DEPTH` deep. Refs: #4704.
fn script_opts_out(
    cmd: &str,
    excluded: &[ExcludePattern],
    prefixes: &[String],
    depth: usize,
) -> bool {
    if depth >= MAX_PREFIX_DEPTH {
        return false;
    }
    let Some(wrapper) = parse_shell_wrapper(cmd) else {
        return false;
    };
    let Some(script) = wrapper.script(cmd) else {
        return false;
    };
    // The shell it starts joins the script's continuations. A script it may read
    // otherwise cannot be read for an opt-out, so it is not routed whole.
    let Ok(script) = join_continuations(script) else {
        return true;
    };
    split_for_classify(&script).into_iter().any(|seg| {
        let lex = CompoundLex::new(seg.text);
        let Some(whole) = lex.whole() else {
            return false;
        };
        let words = whole.words();
        let line = whole.line(&words);
        let walk = Walk::run(&line, prefixes, 0, Position::START, 0, AtBypass::Stop);
        matches!(walk.stop, Stop::Disabled(_))
            || walk.command().is_some_and(|at| {
                decide(
                    &line,
                    at,
                    excluded,
                    prefixes,
                    RewriteContext::Normal,
                    MAX_SHELL_WRAPPER_DEPTH,
                ) == Some(Decision::Excluded)
                    || command_from(&line, at).is_some_and(|inner| {
                        script_opts_out(inner.as_str(), excluded, prefixes, depth + 1)
                    })
            })
    })
}

/// A command line and its tokens, lexed once. Every line of a block, segment
/// and pipeline stage the rewrite reads is a [`Slice`] of these tokens, and
/// every edit it makes is a span of `text`.
struct CompoundLex<'a> {
    text: &'a str,
    tokens: Vec<Token<'a>>,
}

impl<'a> CompoundLex<'a> {
    /// `line` without the blanks at either end, and its tokens.
    fn new(line: &'a str) -> Self {
        let (text, tokens) = tokenize_trimmed(line);
        Self { text, tokens }
    }

    /// The whole line; `None` when it holds nothing but spaces.
    fn whole(&self) -> Option<Slice<'a, '_>> {
        Slice::new(self.text, &self.tokens)
    }

    fn has_heredoc(&self) -> bool {
        tokens_have_heredoc(&self.tokens)
    }
}

/// The tokens of one command, or of one line of commands, from its first word
/// to the end of its last. A command ends where its last word does, and an
/// escaped or quoted blank belongs to that word (`head\ ` names the program
/// `head␠`). Everything outside the slice is emitted as written.
#[derive(Clone, Copy)]
struct Slice<'a, 't> {
    /// The whole text the tokens were lexed from; offsets index into it.
    text: &'a str,
    /// Neither the first nor the last is a space.
    tokens: &'t [Token<'a>],
}

impl<'a, 't> Slice<'a, 't> {
    /// The command in `tokens`, without the spaces at either end; `None` when
    /// they are all spaces.
    fn new(text: &'a str, tokens: &'t [Token<'a>]) -> Option<Self> {
        let (first, last) = content_bounds(tokens)?;
        Some(Self {
            text,
            tokens: &tokens[first..=last],
        })
    }

    fn start(&self) -> usize {
        self.tokens[0].offset
    }

    fn end(&self) -> usize {
        self.tokens[self.tokens.len() - 1].end()
    }

    fn as_str(&self) -> &'a str {
        &self.text[self.start()..self.end()]
    }

    /// The words the tokens form.
    fn words(&self) -> Vec<Word<'a>> {
        words(self.text, self.tokens)
    }

    /// The command as a [`Line`] over `words`, its own words.
    fn line<'w>(&self, words: &'w [Word<'a>]) -> Line<'w>
    where
        'a: 'w,
        't: 'w,
    {
        Line {
            text: self.text,
            words,
            tokens: self.tokens,
        }
    }

    /// The words with their quotes and escapes resolved.
    fn argv(&self) -> Vec<String> {
        resolve_words(&self.words())
    }

    /// Where the run of redirects and the comment that ends the command starts,
    /// each redirect taken with the operand that follows it, if any.
    fn trailing_redirect_start(&self) -> Option<usize> {
        let mut toks = self
            .tokens
            .iter()
            .rev()
            .filter(|tok| !tok.is_space())
            .peekable();
        let mut start = None;
        while let Some(tok) = toks.next() {
            match tok.kind {
                TokenKind::Comment | TokenKind::Redirect => start = Some(tok.offset),
                TokenKind::Arg => {
                    let takes_it = |prev: &&Token<'_>| {
                        prev.kind == TokenKind::Redirect && redirect_takes_a_word(prev.value)
                    };
                    match toks.next_if(takes_it) {
                        Some(redirect) => start = Some(redirect.offset),
                        None => break,
                    }
                }
                _ => break,
            }
        }
        start
    }

    /// The command up to the token at `offset`, that token excluded; `None`
    /// when nothing but spaces comes before it.
    fn before(&self, offset: usize) -> Option<Self> {
        let count = self.tokens.partition_point(|tok| tok.offset < offset);
        Self::new(self.text, &self.tokens[..count])
    }
}

/// The words of the tokens before `end`, which falls on a token boundary,
/// given the words of a command that runs on past it: a word the boundary
/// cuts, as in `status>out`, ends there.
fn words_before<'a>(text: &'a str, words: &[Word<'a>], end: usize) -> Vec<Word<'a>> {
    words
        .iter()
        .take_while(|word| word.start < end)
        .map(|word| Word {
            text: &text[word.start..word.end.min(end)],
            end: word.end.min(end),
            ..*word
        })
        .collect()
}

/// One transparent layer a walk peeled off the front of a command: the words
/// it covers in the command's own lex, its kind, and where the walk stood
/// behind it. Everything a rewrite does with a layer is a span of the
/// command's text.
type Layer = Peel<LayerKind>;

/// What a walk does at an assignment run that sets `RTK_DISABLED`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AtBypass {
    /// It stops there, and the rewrite is refused (#345).
    Stop,
    /// It reads past the run, for the report's question of what the rewrite would do
    /// without the bypass.
    ReadPast,
}

/// Why a walk ended where it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// At the command word, or past every word: the word's index.
    Command(usize),
    /// At an assignment run that sets `RTK_DISABLED` and has a command behind
    /// it: the rewrite is refused (#345). The word the run starts at.
    Disabled(usize),
    /// At a layer with nothing after it: the layer.
    Nothing(Layer),
    /// [`MAX_PREFIX_DEPTH`] layers deep, with the command unseen.
    Depth,
}

/// A command's transparent layers, peeled left to right in one pass over the
/// words and tokens of its one lex, and the word the command under them
/// starts at (it runs to the end of the line), held by [`Stop::Command`].
struct Walk {
    layers: Vec<Layer>,
    stop: Stop,
}

impl Walk {
    /// The word the command under the layers starts at; `None` when the walk
    /// stopped with nothing to decide about, past the last word when the
    /// layers took every word.
    fn command(&self) -> Option<usize> {
        match self.stop {
            Stop::Command(at) => Some(at),
            _ => None,
        }
    }

    /// Whether the walk stopped at an `RTK_DISABLED=` run.
    fn bypass(&self) -> bool {
        matches!(self.stop, Stop::Disabled(_))
    }

    /// Peels `line`'s layers from word `from`, each read at the position the
    /// one before it left ([`Position`]), starting at `pos`. Stops at a
    /// command word, at a layer that [`ends_the_walk`], or at
    /// [`MAX_PREFIX_DEPTH`] layers counted from `depth`.
    ///
    /// With [`AtBypass::ReadPast`], an `RTK_DISABLED=` run is read past instead of
    /// stopping the walk, as the report does to ask what the rewrite would do
    /// without the bypass ([`read_call`]). The run counts as the words that are left once its
    /// `RTK_DISABLED=` ones are taken out: none, when it held no other, so the
    /// walk goes on from where it stood in front of the run (`RTK_DISABLED=1 time
    /// cargo test` reads `time` as the reserved word), and an ordinary assignment
    /// layer, which leaves the walk inside a command, when it did.
    fn run(
        line: &Line<'_>,
        prefixes: &[String],
        from: usize,
        mut pos: Position,
        mut depth: usize,
        at_bypass: AtBypass,
    ) -> Self {
        let mut layers = Vec::new();
        let mut at = from;
        loop {
            if depth >= MAX_PREFIX_DEPTH {
                // No further layer is peeled, but a quoted shell wrapper here
                // is still the command: its script is the one thing left to
                // rewrite (`exec … exec bash -c '…'`).
                let wrapper = command_from(line, at)
                    .is_some_and(|cmd| parse_shell_wrapper(cmd.as_str()).is_some());
                if wrapper {
                    break;
                }
                return Walk {
                    layers,
                    stop: Stop::Depth,
                };
            }
            let Some(layer) = families::peel(
                line,
                at,
                families::ALL,
                prefixes,
                pos,
                walker::AssignmentMode::Attested,
            ) else {
                break;
            };
            match ends_the_walk(line, &layer) {
                Some(Stop::Disabled(_)) if at_bypass == AtBypass::ReadPast => {
                    if sets_rtk_disabled(&line.words[layer.word..layer.end]).all(|sets| sets) {
                        at = layer.end;
                        continue;
                    }
                }
                Some(stop) => return Walk { layers, stop },
                None => {}
            }
            layers.push(layer);
            at = layer.end;
            pos = layer.next;
            depth += 1;
        }
        Walk {
            layers,
            stop: Stop::Command(at),
        }
    }
}

/// Whether `layer` ends the walk instead of becoming one of its layers: a
/// layer with nothing after it, which is no more the command than a wrapper
/// of one, or an assignment run that sets `RTK_DISABLED` (#345). An
/// assignment run with no command behind it (`RTK_DISABLED=1; git status`)
/// is a statement of its own, and disables nothing.
fn ends_the_walk(line: &Line<'_>, layer: &Layer) -> Option<Stop> {
    if layer.end >= line.words.len() {
        return Some(Stop::Nothing(*layer));
    }
    (layer.kind == LayerKind::Assignments
        && words_set_rtk_disabled(&line.words[layer.word..layer.end]))
    .then_some(Stop::Disabled(layer.word))
}

/// What deciding about one command found.
#[derive(Debug, PartialEq, Eq)]
enum Decision {
    /// The command already runs through rtk.
    Keep,
    Rewrite(Edit),
    /// The command is a quoted shell script in which a command was refused at
    /// `RTK_DISABLED=`, rewritten for its other commands if any of them is.
    /// Rewritten, it settles the command as a rewrite does; left as written,
    /// it settles nothing, and a routable wrapper around it is not matched
    /// whole ([`script_opts_out`]). The script the first walk reaches draws the
    /// #508 warning either way.
    Disabled(Option<Edit>),
    /// The command is one `exclude_commands` names, as written or as the tool
    /// a rule routes it to.
    Excluded,
}

/// What deciding about one command found: its edit, if any, and whether it was refused at
/// `RTK_DISABLED=`: a walk stopped there without anything else deciding about
/// the command, or the quoted script the first walk reached, or the one a
/// fall-through settled on, refused a command of its own
/// ([`Decision::Disabled`]).
#[derive(Debug)]
struct Outcome {
    edit: Option<Edit>,
    disabled: bool,
    /// Whether the command's first walk stopped at an `RTK_DISABLED=` run, or else a walk
    /// of the search it fell back to. It marks the command for the report's second
    /// rewrite, which reads the run past; a search walk that met a run counts even when
    /// the fall-through then rewrites the command, which only costs that second rewrite.
    bypass: bool,
    /// The word the decision settled at: the command word of the first walk, or the
    /// routable wrapper or the command behind a user prefix that the fall-through search
    /// matched. `None` when nothing settled, which leaves the command as it is.
    word: Option<usize>,
    /// How the walk the decision ended in stopped, and the word of the last layer it
    /// peeled: the first walk, or when nothing settled and a user prefix led the search to
    /// a walk of its own that found a command, the one of those that stops furthest on.
    stop: Stop,
    layer: Option<usize>,
    /// The walks the rewrite ran (test builds only).
    #[cfg(test)]
    walks: usize,
}

/// The rewrite of the command `cmd` in `context`: its edit, if any.
fn rewrite_segment(
    cmd: Slice<'_, '_>,
    excluded: &[ExcludePattern],
    transparent_prefixes: &[String],
    context: RewriteContext,
    shell_wrapper_depth: usize,
    at_bypass: AtBypass,
) -> Outcome {
    let words = cmd.words();
    let line = cmd.line(&words);
    decide_segment(
        &line,
        excluded,
        transparent_prefixes,
        context,
        shell_wrapper_depth,
        at_bypass,
    )
}

/// Decides about the command `line` in `context`: the one decision procedure of the
/// rewrite and of the report, which reads the command it settles at.
///
/// The command's layers are walked once ([`Walk::run`]) over one [`Line`],
/// the command under them is decided about, and when that decides nothing the
/// layers are read again ([`Search::fall_back`]). Every rewrite is an edit
/// against the text the command's tokens index.
fn decide_segment(
    line: &Line<'_>,
    excluded: &[ExcludePattern],
    transparent_prefixes: &[String],
    context: RewriteContext,
    shell_wrapper_depth: usize,
    at_bypass: AtBypass,
) -> Outcome {
    let walk = Walk::run(
        line,
        transparent_prefixes,
        0,
        context.position(),
        0,
        at_bypass,
    );
    let (stop, layer) = (walk.stop, walk.layers.last().map(|layer| layer.word));
    let (command, walk_bypass) = (walk.command(), walk.bypass());
    let mut search = Search::new(
        line,
        excluded,
        transparent_prefixes,
        context,
        shell_wrapper_depth,
        at_bypass,
    );
    let first = command.and_then(|at| search.decide(at));
    let edit = |decision| match decision {
        Some(Decision::Rewrite(edit)) => Some(edit),
        Some(Decision::Disabled(edit)) => edit,
        _ => None,
    };
    // The script the first walk reaches warns as a command the walk stops at
    // does, whether or not something else then settles the line.
    let first_disabled = matches!(first, Some(Decision::Disabled(_)));
    if let Some(decision) = decided(first) {
        return Outcome {
            disabled: first_disabled,
            edit: edit(Some(decision)),
            bypass: walk_bypass,
            word: command,
            stop,
            layer,
            #[cfg(test)]
            walks: search.walks,
        };
    }
    let settled = search.fall_back(walk.layers);
    let bypass = walk_bypass || search.bypass;
    let (word, decision) = match settled {
        Some((word, decision)) => (Some(word), Some(decision)),
        None => (None, None),
    };
    // Where nothing settled, the command is the one the search read furthest on.
    let (stop, layer) = match search.ended {
        Some((at, layer)) if word.is_none() => (Stop::Command(at), Some(layer)),
        _ => (stop, layer),
    };
    // A fall-through that wins over a walk that stopped at the prefix draws no
    // warning; the script the first walk reached, or a winning one, that
    // refused a command of its own does.
    let disabled = first_disabled
        || match &decision {
            None => bypass,
            Some(decision) => matches!(decision, Decision::Disabled(_)),
        };
    Outcome {
        edit: edit(decision),
        disabled,
        bypass,
        word,
        stop,
        layer,
        #[cfg(test)]
        walks: search.walks,
    }
}

/// What a search for a fall-through concluded about what a routable wrapper
/// wraps, from the weakest answer to the strongest: when several walks
/// answer, the strongest holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Refusal {
    Allowed,
    /// The walk stopped at an option under `exclude_commands`, which leaves
    /// the command behind it unread: the wrapper is not matched whole, and a
    /// user prefix that starts where it does is tried.
    Unread,
    /// Refused: something wrapped is excluded, or out of sight.
    Refused,
    /// Refused because a walk stopped at `RTK_DISABLED=`.
    Disabled,
}

/// One walk still to search for a fall-through: its layers, `layers[..upto]`
/// left to try, innermost first, and the depth `layers[0]` was peeled at, so
/// that `layers[i]` sits `depth + i` layers deep.
struct Frame {
    layers: Vec<Layer>,
    depth: usize,
    upto: usize,
}

/// The state of one search for a fall-through over the layers of one command.
struct Search<'l, 'a> {
    line: &'l Line<'a>,
    excluded: &'l [ExcludePattern],
    prefixes: &'l [String],
    context: RewriteContext,
    shell_wrapper_depth: usize,
    /// When set, the search decides nothing and records instead every word a
    /// command would be decided at ([`shell_wrapper_positions`]).
    reached: Option<Vec<usize>>,
    /// `(word, depth)` pairs already tried: a retry depends on nothing else.
    visited: HashSet<(usize, usize)>,
    /// [`Search::walk_refuses`]' answers, by where a walk started, how deep,
    /// and the position it read from.
    refusals: HashMap<(usize, usize, Position), Refusal>,
    /// Whether a walk of the search stopped at `RTK_DISABLED=`.
    bypass: bool,
    /// The command word and last layer of the walk behind a user prefix that stopped
    /// furthest on, among those that found a command.
    ended: Option<(usize, usize)>,
    /// What a walk of the search does at an `RTK_DISABLED=` run.
    at_bypass: AtBypass,
    #[cfg(test)]
    walks: usize,
}

impl<'l, 'a> Search<'l, 'a> {
    /// A search that decides, with no walk made yet beyond the command's first.
    fn new(
        line: &'l Line<'a>,
        excluded: &'l [ExcludePattern],
        prefixes: &'l [String],
        context: RewriteContext,
        shell_wrapper_depth: usize,
        at_bypass: AtBypass,
    ) -> Self {
        Search {
            line,
            excluded,
            prefixes,
            context,
            shell_wrapper_depth,
            reached: None,
            visited: HashSet::new(),
            refusals: HashMap::new(),
            bypass: false,
            ended: None,
            at_bypass,
            #[cfg(test)]
            walks: 1,
        }
    }

    fn walk(&mut self, from: usize, pos: Position, depth: usize) -> Walk {
        #[cfg(test)]
        {
            self.walks += 1;
        }
        let walk = Walk::run(self.line, self.prefixes, from, pos, depth, self.at_bypass);
        self.bypass |= walk.bypass();
        walk
    }

    fn decide(&mut self, word: usize) -> Option<Decision> {
        if let Some(reached) = &mut self.reached {
            reached.push(word);
            return None;
        }
        decide(
            self.line,
            word,
            self.excluded,
            self.prefixes,
            self.context,
            self.shell_wrapper_depth,
        )
    }

    /// The user prefix that starts at word `word`, if any.
    fn user_prefix(&self, word: usize) -> Option<Peel<LayerKind>> {
        walker::peel_literal_prefix(
            self.line,
            word,
            self.prefixes,
            LayerKind::UserPrefix,
            AFTER_USER_PREFIX,
        )
    }

    /// Whether a user prefix ending at word `end` leaves no command to read
    /// behind it: one that ends inside the words of one of `layers`, the
    /// layers it covers (`nice` inside `nice -5`, `nice timeout` inside `nice
    /// timeout 5`), would leave that layer's own flags as the command, and one
    /// with nothing behind it leaves nothing to decide about.
    fn prefix_leaves_no_command(&self, end: usize, layers: &[Layer]) -> bool {
        end >= self.line.words.len()
            || layers
                .iter()
                .any(|l| l.kind != LayerKind::UserPrefix && l.word < end && end < l.end)
    }

    /// #2768: when nothing is decided about the command, each layer's own
    /// text is read again at that layer's position and depth, innermost
    /// first.
    ///
    /// A user prefix that starts at the layer is read first, whatever the
    /// layer's kind: `transparent_prefixes = ["nice -n 19 ionice"]` rewrites
    /// `nice -n 19 ionice git status` although the command under `nice`'s own
    /// peel (`ionice git status`) has no rewrite. That prefix is the answer:
    /// its own walk is searched the same way, and the layer is not also tried
    /// whole. When no prefix matches, only a routable layer (`uv run`) may be
    /// matched whole by a rule, and only when [`Search::fallthrough_refused`]
    /// allows it; any other layer runs its command without changing which
    /// program runs, so a command with no rewrite of its own leaves it as
    /// written. A reserved word is bash's, and no prefix takes it.
    ///
    /// Every layer any walk produces is a candidate. The layers of a walk made
    /// here are tried before the shallower layers of the walk that led to it,
    /// and each walk's layers are kept apart, so a branch that leads nowhere
    /// adds nothing to one that decides. `(word, depth)` is recorded once its
    /// prefix has been tried (a frame that skips it because the prefix ends
    /// inside one of its own layers leaves it for another frame), and reached
    /// a second time it is skipped, which keeps a `uv run uv run … uv run` chain linear in its depth.
    fn fall_back(&mut self, layers: Vec<Layer>) -> Option<(usize, Decision)> {
        let upto = layers.len();
        let mut stack = vec![Frame {
            layers,
            depth: 0,
            upto,
        }];
        while let Some(mut frame) = stack.pop() {
            while frame.upto > 0 {
                frame.upto -= 1;
                let idx = frame.upto;
                let layer = frame.layers[idx];
                if matches!(layer.kind, LayerKind::UserPrefix | LayerKind::ReservedWord) {
                    continue;
                }
                let depth = frame.depth + idx;
                let mut routable = layer.kind == LayerKind::RoutableWrapper;
                if routable {
                    match self.fallthrough_refused(&layer, depth) {
                        Refusal::Allowed => {}
                        Refusal::Unread => routable = false,
                        Refusal::Refused | Refusal::Disabled => continue,
                    }
                }
                if self.visited.contains(&(layer.word, depth)) {
                    continue;
                }
                let Some(user) = self.user_prefix(layer.word) else {
                    self.visited.insert((layer.word, depth));
                    if routable && let Some(decision) = decided(self.decide(layer.word)) {
                        return Some((layer.word, decision));
                    }
                    continue;
                };
                if self.prefix_leaves_no_command(user.end, &frame.layers[idx..]) {
                    continue;
                }
                self.visited.insert((layer.word, depth));
                let alt = self.walk(user.end, user.next, depth + 1);
                if let Some(at) = alt.command() {
                    if let Some(decision) = decided(self.decide(at)) {
                        return Some((at, decision));
                    }
                    if self.ended.is_none_or(|(furthest, _)| furthest < at) {
                        let layer = alt.layers.last().map_or(user.word, |layer| layer.word);
                        self.ended = Some((at, layer));
                    }
                }
                let mut layers = vec![user];
                layers.extend(alt.layers);
                let upto = layers.len();
                // This frame's shallower layers resume after the new walk's.
                stack.push(frame);
                stack.push(Frame {
                    layers,
                    depth,
                    upto,
                });
                break;
            }
        }
        None
    }

    /// Whether a routable layer's own text must not be matched whole: the
    /// command it wraps was left for a reason a whole-string match would undo.
    ///
    /// - A `NAME=value` word right behind `uv run` is a program's name, since
    ///   `uv run` is a program and nothing behind it starts a simple command.
    ///   Matching the whole string would hand that word to `uv run` as its
    ///   command (`uv run RTK_DISABLED=1 git status`). `env` is a program too,
    ///   and falls through (`uv run env python x.py`).
    /// - Everything else is read by walking what the wrapper wraps as the
    ///   rewrite walks it ([`Search::walk_refuses`]), from `depth`: the same
    ///   peels, the same user-prefix retries, the same depth budget. A walk
    ///   that stops at `RTK_DISABLED=` refuses, and so does one whose command
    ///   `exclude_commands` covers, as [`decide`] reads it, on its words as
    ///   bash runs them ([`command_is_excluded`]): under `exclude_commands =
    ///   ["pytest"]`, `uv run python -m pytest`, `uv run timeout 5 pytest`,
    ///   `uv run nice python -m pytest` and `uv run 'pytest'` are refused as
    ///   `uv run pytest` is. What the wrapper wraps,
    ///   as written and past an assignment run, is checked too (`uv run env`
    ///   under an excluded `env`). A walk that runs out of depth hides its
    ///   command, and counts as excluded. So does a quoted shell script whose
    ///   commands include one refused at `RTK_DISABLED=` or under
    ///   `exclude_commands` ([`script_opts_out`]): `uv run bash -c 'pytest'`.
    /// - Under exclusions, a walk that stops at an option (`uv run --with x
    ///   pytest`), which is the wrapper's own and leaves the command behind it
    ///   unread, keeps the wrapper from being matched whole; a user prefix
    ///   that starts where the wrapper does is tried
    ///   ([`Refusal::Unread`]). A `--` right behind the wrapper is read
    ///   through: what follows it is the command (`uv run -- pytest`).
    fn fallthrough_refused(&mut self, layer: &Layer, depth: usize) -> Refusal {
        let words = self.line.words;
        let mut from = layer.end;
        if !self.excluded.is_empty() && words.get(from).is_some_and(|w| is_dash_dash(w.text)) {
            from += 1;
        }
        let Some(inner) = words.get(from) else {
            return Refusal::Refused;
        };
        if walker::is_assignment_word(inner.text) {
            return Refusal::Refused;
        }
        if !self.excluded.is_empty() {
            let behind_env = walker::peel_assignments(
                self.line,
                from,
                families::ALL,
                layer.next,
                walker::AssignmentMode::Attested,
                LayerKind::Assignments,
            )
            .map_or(from, |run| run.end);
            let mut excluded = |at| self.decide(at) == Some(Decision::Excluded);
            if excluded(from) || (behind_env != from && excluded(behind_env)) {
                return Refusal::Refused;
            }
        }
        self.walk_refuses(from, layer.next, depth + 1, Some(from))
    }

    /// What a walk from `(from, pos, depth)`, the start of what a routable
    /// wrapper wraps, means for its fall-through ([`Search::fallthrough_refused`]):
    /// its own stop, and those of the walks a user prefix starting at one of
    /// its layers reads out of the same words. Remembered per start, so the
    /// candidates of one search share the work.
    ///
    /// `not_excluded` is a word the caller has already found `exclude_commands`
    /// does not cover, which the walk does not decide about again.
    fn walk_refuses(
        &mut self,
        from: usize,
        pos: Position,
        depth: usize,
        not_excluded: Option<usize>,
    ) -> Refusal {
        let key = (from, depth, pos);
        if let Some(&known) = self.refusals.get(&key) {
            return known;
        }
        let walk = self.walk(from, pos, depth);
        let excluding = !self.excluded.is_empty();
        let mut refused = match walk.stop {
            Stop::Disabled(_) => Refusal::Disabled,
            Stop::Depth if excluding => Refusal::Refused,
            Stop::Command(at)
                if excluding
                    && not_excluded != Some(at)
                    && self.decide(at) == Some(Decision::Excluded) =>
            {
                Refusal::Refused
            }
            // A quoted script that runs an opted-out command.
            Stop::Command(at)
                if command_from(self.line, at).is_some_and(|cmd| {
                    script_opts_out(cmd.as_str(), self.excluded, self.prefixes, 0)
                }) =>
            {
                Refusal::Refused
            }
            // A command word that is an option is a wrapper's own, which
            // hides the command behind it.
            Stop::Command(at)
                if excluding
                    && self
                        .line
                        .words
                        .get(at)
                        .is_some_and(|w| head_is_an_option(w.text)) =>
            {
                Refusal::Unread
            }
            // A program spelled by a path that a layer's word names hides
            // the command behind it.
            Stop::Command(at)
                if excluding && walker::is_path_spelled_head(self.line, at, families::ALL) =>
            {
                Refusal::Refused
            }
            Stop::Command(_) | Stop::Depth | Stop::Nothing(_) => Refusal::Allowed,
        };
        for (idx, walked) in walk.layers.iter().enumerate() {
            if refused == Refusal::Disabled {
                break;
            }
            if matches!(walked.kind, LayerKind::UserPrefix | LayerKind::ReservedWord) {
                continue;
            }
            let Some(user) = self.user_prefix(walked.word) else {
                continue;
            };
            if self.prefix_leaves_no_command(user.end, &walk.layers[idx..]) {
                continue;
            }
            let other = self.walk_refuses(user.end, user.next, depth + idx + 1, None);
            refused = refused.max(other);
        }
        self.refusals.insert(key, refused);
        refused
    }
}

/// A decision that settles the command, so no fall-through is looked for: a
/// rewrite, including a quoted script rewritten around a command it refused,
/// or a command left as it is because it already runs rtk.
fn decided(decision: Option<Decision>) -> Option<Decision> {
    decision.filter(|decision| {
        matches!(
            decision,
            Decision::Rewrite(_) | Decision::Keep | Decision::Disabled(Some(_))
        )
    })
}

/// How [`arg_tokenizer::tokenize`] reads `word`, as the shell resolves it
/// (`"-s"` is `-s`), as one argument: an option, `--` or a positional.
fn resolved_arg_kind(word: &str) -> Option<ArgKind> {
    let resolved = [resolve_word_text(word)];
    arg_tokenizer::tokenize(&resolved)
        .first()
        .map(|token| token.kind)
}

/// Whether `word`, as the shell resolves it, is `--`.
fn is_dash_dash(word: &str) -> bool {
    resolved_arg_kind(word) == Some(ArgKind::DashDash)
}

/// Whether the word a command starts with, as the shell resolves it (`"-s"` is
/// `-s`), is an option or `--` rather than a program's name: a wrapper's own
/// flag it does not declare, or `--`. No command is named that.
fn head_is_an_option(word: &str) -> bool {
    resolved_arg_kind(word).is_some_and(|kind| kind != ArgKind::Positional)
}

/// Whether `exclude_commands` covers the command, up to where it ends (the
/// redirections behind it are no part of it). A pattern covers it when it
/// matches the command either as typed, `raw`, or as bash runs it: the words
/// `argv`, their quotes and escapes removed, with the first word's absolute
/// path left out, or in the spelling of the tool a rule routes it to
/// ([`tool_form`]: `python -m pytest` is `pytest`). The words are read in one
/// spelling ([`spell_words`]), so `'pytest' -x`, `\pytest -x` and
/// `'/opt/my tools/pytest' -x` are excluded with `pytest` and so with
/// `^'pytest'`, and `'pytest x'`, which runs a program named `pytest x`, is
/// not excluded with `pytest`.
fn command_is_excluded(
    raw: &str,
    spelled: &str,
    argv: &[String],
    classification: &Classification,
    excluded: &[ExcludePattern],
    position: Position,
) -> bool {
    if excluded.is_empty() {
        return false;
    }
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    let args = args.iter().map(String::as_str);
    let as_run = spell_words(std::iter::once(program.as_str()).chain(args.clone()));
    // The program's basename, read off its one word as it is resolved.
    let named = match dir_stripped(program) {
        Some(base) => spell_words(std::iter::once(base).chain(args)),
        None => as_run.clone(),
    };
    // The command as typed, with the directory of its program left out. The
    // first word is cut at its last `/` only where it is written plain; a
    // quoted or escaped one may hold a blank and a `/` in one name, and the
    // words bash runs ([`named`]) read it right.
    let typed: Cow<'_, str> = match (raw.strip_prefix(spelled), dir_stripped(spelled)) {
        (Some(rest), Some(base)) if !spelled.contains(['\'', '"', '\\']) => {
            Cow::Owned(format!("{base}{rest}"))
        }
        _ => Cow::Borrowed(raw),
    };
    if [raw, typed.as_ref(), as_run.as_str(), named.as_str()]
        .into_iter()
        .any(|text| is_excluded(text, excluded))
    {
        return true;
    }
    // The tool a rule routes the command to, read off the command as typed
    // and off the words bash runs: `npx "playwright" test` is `npx playwright
    // test`. The words are classified again only when they spell something
    // other than what was classified.
    let as_words = (named != typed || !matches!(classification, Classification::Supported { .. }))
        .then(|| classify_command_from(&named, position));
    [Some(classification), as_words.as_ref()]
        .into_iter()
        .flatten()
        .any(|class| {
            matches!(class, Classification::Supported { rule, .. }
                if [typed.as_ref(), named.as_str()]
                    .into_iter()
                    .enumerate()
                    .any(|(i, text)| (i == 0 || text != typed)
                        && is_excluded(&tool_form(text, &RULES[*rule]), excluded)))
        })
}

/// `word` without its directory, when it names one and a non-empty name
/// follows it.
fn dir_stripped(word: &str) -> Option<&str> {
    let base = walker::basename(word);
    (!base.is_empty() && base != word).then_some(base)
}

/// `words` as the one text a pattern of `exclude_commands` reads: one space
/// between two words, and a blank inside a word behind a backslash, as bash
/// reads it, so that a blank of the text separates two words exactly where
/// bash separates them. Every other character is the word's own.
fn spell_words<'w>(words: impl IntoIterator<Item = &'w str>) -> String {
    let mut text = String::new();
    for (index, word) in words.into_iter().enumerate() {
        if index > 0 {
            text.push(' ');
        }
        for c in word.chars() {
            if is_ifs(c) {
                text.push('\\');
            }
            text.push(c);
        }
    }
    text
}

/// Decides about the command that starts at word `word` of `line`, which a
/// walk found under its layers or which is a routable layer's own text.
///
/// The command is classified where its segment starts (`context`), not where
/// the walk stands behind its layers. The two differ only in whether the
/// first word is grammar, and the segment's start is the stricter reading: a
/// `[[` or `((` behind a wrapper or an assignment (`a=1 [[ -f a ]]`) is left
/// as written, as the rewrite has always left it, rather than read as a
/// program that takes arguments.
///
/// A command whose first word is an assignment is a program named like one:
/// the walk peels an assignment run wherever bash reads one, so one left here
/// is a `NAME=value` behind `timeout` or `exec`, which bash runs as a command.
/// A first word that is an option is a wrapper's own, a flag it does not
/// declare or `--`, and no command is named that. Neither is rewritten.
///
/// Exclusion is decided before anything that depends on the context, so a
/// command `exclude_commands` names is [`Decision::Excluded`] wherever it
/// sits. A quoted shell script is the exception: it is decided first, and
/// rewritten inside its quotes with its own commands checked against
/// `exclude_commands`, whatever the pattern says of the shell that runs it.
fn decide(
    line: &Line<'_>,
    word: usize,
    excluded: &[ExcludePattern],
    transparent_prefixes: &[String],
    context: RewriteContext,
    shell_wrapper_depth: usize,
) -> Option<Decision> {
    // A quoted `sh|bash|zsh|fish -c` script is rewritten inside its quotes, one
    // wrapper deep, wherever the walk reached it: behind a transparent prefix
    // (`direnv exec . bash -c '…'`) as well as on its own.
    if shell_wrapper_depth < MAX_SHELL_WRAPPER_DEPTH
        && let Some(cmd) = command_from(line, word)
        && let Some((rewritten, disabled)) = rewrite_shell_wrapper(
            cmd.as_str(),
            excluded,
            transparent_prefixes,
            shell_wrapper_depth,
        )
    {
        let edit = rewritten.map(|text| Edit {
            span: cmd.start()..cmd.end(),
            text,
        });
        // A command of the script refused at `RTK_DISABLED=` is reported on the
        // decision, which warns for the script the first walk reaches.
        match (edit, disabled) {
            (edit, true) => return Some(Decision::Disabled(edit)),
            (Some(edit), false) => return Some(Decision::Rewrite(edit)),
            (None, false) => {}
        }
    }
    let first = line.words.get(word)?;
    if walker::is_assignment_word(first.text)
        || head_is_an_option(first.text)
        || walker::is_path_spelled_head(line, word, families::ALL)
    {
        return None;
    }
    let text = line.text;
    let slice = command_from(line, word)?;
    let all_words = &line.words[word..];
    // Trailing stderr/stdout redirects are left out of the match and kept as
    // written (#530): `git status 2>&1` matches `git status`.
    let redirect_start = slice.trailing_redirect_start();
    let part = match redirect_start {
        Some(start) => slice.before(start)?,
        None => slice,
    };
    let words: Cow<'_, [Word<'_>]> = match redirect_start {
        Some(start) => Cow::Owned(words_before(text, all_words, start)),
        None => Cow::Borrowed(all_words),
    };
    let cmd_part = part.as_str();
    let redirect_suffix = &text[part.end()..slice.end()];
    let replace = |text: String| {
        Some(Decision::Rewrite(Edit {
            span: part.start()..part.end(),
            text,
        }))
    };
    let argv_cell = OnceCell::new();
    let argv = || argv_cell.get_or_init(|| resolve_words(&words)).as_slice();
    // The program, as bash ends its name: at a space, a tab or a newline.
    let program = words.first().map_or("", |word| word.text);

    // Already RTK — pass through unchanged
    if rtk_invocation(&words).is_some() {
        return Some(Decision::Keep);
    }

    let classification = classify_command_words(text, part.tokens, &words, context.position());
    if !excluded.is_empty()
        && command_is_excluded(
            cmd_part,
            first.text,
            argv(),
            &classification,
            excluded,
            context.position(),
        )
    {
        return Some(Decision::Excluded);
    }

    // A bare `head` or `tail` reads its input and has no line range to map, so
    // only one with arguments takes this branch.
    if context == RewriteContext::Normal && words.len() > 1 && matches!(program, "head" | "tail") {
        return replace(space_before_redirect(
            rewrite_line_range(cmd_part)?,
            redirect_suffix,
        ));
    }

    // A bare `cat` has no options to check and goes on to the filters.
    if program == "cat" && words.len() > 1 && !cat_options_map_to_read(&argv()[1..]) {
        return None;
    }

    let rule = match classification {
        Classification::Supported { rule, .. } => &RULES[rule],
        // TOML-only commands: consult the registry so the hook filters them too (#2179).
        Classification::Unsupported { .. } => {
            if context != RewriteContext::Normal || toml_disabled() {
                return None;
            }
            let normalized = strip_absolute_path(cmd_part);
            let base = split_ifs(&normalized).next().unwrap_or("");
            if is_rtk_reserved_command(base) || !command_matches_filter(&normalized) {
                return None;
            }
            return Some(Decision::Rewrite(Edit {
                span: part.start()..part.start(),
                text: "rtk ".to_string(),
            }));
        }
        Classification::Ignored => return None,
    };

    if context == RewriteContext::PipelineFinal
        && (!rule.pipeline_safety.final_safe() || !pipeline_command_is_safe(rule.rtk_cmd, argv))
    {
        return None;
    }
    // #3171
    if context == RewriteContext::PipelineProducer
        && (!rule.pipeline_safety.producer_safe()
            || !pipeline_command_is_safe(rule.rtk_cmd, argv)
            || !producer_output_is_line_faithful(rule.rtk_cmd, cmd_part, argv))
    {
        return None;
    }

    // `replace` spans the command part only, so a trailing redirect stays
    // exactly as typed: `golangci-lint run 2>&1` becomes
    // `rtk golangci-lint run 2>&1`.
    if rule.rtk_cmd == "rtk cargo"
        && cmd_part
            .strip_prefix("cargo")
            .is_some_and(|tail| tail.starts_with([' ', '\t']))
    {
        return replace(format!("rtk {cmd_part}"));
    }
    if rule.rtk_cmd == "rtk golangci-lint run"
        && let Some(parts) = golangci_run_parts(text, &words)
    {
        let text = if parts.global_segment.is_empty() {
            format!("rtk golangci-lint {}", parts.run_segment)
        } else {
            format!(
                "rtk golangci-lint {} {}",
                parts.global_segment, parts.run_segment
            )
        };
        return replace(text);
    }

    // #196: gh with --json/--jq/--template produces structured output that
    // rtk gh would corrupt — skip rewrite so the caller gets raw JSON.
    if rule.rtk_cmd == "rtk gh" {
        let args_lower = cmd_part.to_lowercase();
        if args_lower.contains("--json")
            || args_lower.contains("--jq")
            || args_lower.contains("--template")
        {
            return None;
        }
    }

    // For the Composer-resolved php tools, normalize the leading invocation
    // (php wrapper + ini flags, ./, vendor/bin, composer bin-dir) exactly as
    // classify_command does, so a small canonical prefix list matches every
    // invocation form instead of enumerating each literal spelling.
    let php_normalized = php_tool_form(cmd_part, rule.rtk_cmd);
    let strip_target = php_normalized.as_deref().unwrap_or(cmd_part);

    // Try each rewrite prefix (longest first) with word-boundary check
    for &prefix in rule.rewrite_prefixes {
        if let Some(rest) = strip_word_prefix(strip_target, prefix) {
            return replace(if rest.is_empty() {
                rule.rtk_cmd.to_string()
            } else {
                format!("{} {}", rule.rtk_cmd, rest)
            });
        }
    }

    None
}

/// Whether `cat`, given `args`, maps onto `rtk read`: it names at least one
/// file, and every option it is given has an `rtk read` equivalent. Only `-n`
/// (line numbers) does: most others (`-v`, `-A`, `-e`, `-t`, `-s`, `-b`,
/// `--show-all`, …) mean something `rtk read` does not do, or nothing it
/// accepts, and a `--` refuses too. Without a file `cat` reads its input,
/// which `rtk read -n` does not. `args` are read as `cat` receives them, so a
/// quoted `'-A'` is an option.
fn cat_options_map_to_read(args: &[String]) -> bool {
    let parsed = arg_tokenizer::tokenize(args);
    parsed.iter().any(|arg| arg.kind == ArgKind::Positional)
        && parsed.iter().all(|arg| match arg.kind {
            ArgKind::Positional => true,
            ArgKind::Short => {
                arg.text == "n" && args.get(arg.source_index).is_some_and(|a| a == "-n")
            }
            ArgKind::Long | ArgKind::DashDash => false,
        })
}

/// The tool-name portion of a matched rewrite prefix: the shortest token-suffix of
/// `prefix` that is itself a rewrite prefix of the same rule. That peels the wrapper
/// (`npx`, `pnpm exec`, `python3 -m`, `bundle exec`) while keeping a subcommand the
/// rule treats as part of the tool, so `golangci-lint run` and `next build` survive
/// intact instead of collapsing to `run` and `build`.
fn tool_portion(prefix: &'static str, rule: &RtkRule) -> &'static str {
    let mut best = prefix;
    let mut rest = prefix;
    while let Some(pos) = rest.find(' ') {
        rest = &rest[pos + 1..];
        if rule.rewrite_prefixes.contains(&rest) {
            best = rest;
        }
    }
    best
}

/// Canonical `<tool> <args>` form of a Composer-resolved PHP tool invocation, peeling
/// the `php` wrapper and its ini flags, a leading `./`, and a vendor/composer bin dir.
/// `None` when `rtk_cmd` is not one of those tools.
///
/// `normalize_php_tool_command` only strips `./` for paths that resolve to a Composer
/// tool, so a plain `./bin/<tool>` would otherwise survive and miss the prefix match.
fn php_tool_form(cmd: &str, rtk_cmd: &str) -> Option<String> {
    rtk_cmd
        .strip_prefix("rtk ")
        .filter(|t| PHP_TOOL_NAMES.contains(t))?;
    let unwrapped = strip_php_wrapper(cmd);
    let unwrapped = unwrapped.strip_prefix("./").unwrap_or(unwrapped);
    Some(normalize_php_tool_command(unwrapped))
}

/// Rewrite a command into the spelling `exclude_commands` is written against.
///
/// An entry names a tool, but the command may spell it with a wrapper
/// (`npx playwright test`), an interpreter (`python3 -m pytest tests/`) or a path
/// (`vendor/bin/phpunit tests/`). Peeling that spelling down to the tool lets one entry
/// cover every form. The arguments are kept, so an anchored pattern still means what it
/// says: `"^ls$"` excludes a bare `ls` without swallowing `ls -la`.
///
/// `rule` is a rule that classified the command, in this spelling or another one of it
/// (the words as typed or as the shell reads them): its `rewrite_prefixes` are the
/// spellings peeled, and its `rtk_cmd` says whether the PHP tool forms apply.
fn tool_form(cmd_clean: &str, rule: &RtkRule) -> String {
    // Same normalization the rewrite path applies, so the exclusion sees the tool
    // whichever way it was spelled — including `php vendor/bin/phpunit`.
    let unwrapped = php_tool_form(cmd_clean, rule.rtk_cmd).unwrap_or_else(|| cmd_clean.to_string());
    // A quoted first word may hold a blank and a `/` in one name, which a cut
    // at the first blank would split; the caller reads it from its words.
    let first_word = unwrapped.split(is_ifs).next().unwrap_or_default();
    let normalized = if first_word.contains(['\'', '"', '\\']) {
        unwrapped
    } else {
        strip_absolute_path(&unwrapped)
    };
    if rule.rtk_cmd == "rtk cargo" {
        return normalize_cargo_command(&normalized);
    }
    rule.rewrite_prefixes
        .iter()
        .find_map(|&prefix| {
            // What follows the prefix is kept as spelled, an empty
            // argument included, so `pytest ''` is not `pytest`.
            let tail = normalized.strip_prefix(prefix)?;
            if !tail.is_empty() && !tail.starts_with(is_ifs) {
                return None;
            }
            // No rewrite prefix carries a path outside its first token, and that
            // token is already a basename here, so `tool_portion` needs no strip.
            let tool = tool_portion(prefix, rule);
            Some(format!("{tool}{tail}"))
        })
        .unwrap_or(normalized)
}

/// The command a line runs, read past each prefix a deny or ask rule should
/// see past, one reading per prefix peeled ([`MatchingReadings`]).
///
/// Claude Code matches those rules past any leading assignment and past a
/// fixed set of wrappers — `timeout`, `time`, `nice`, `nohup`, `stdbuf`,
/// `command`, `builtin`, `noglob` and a bare `xargs` — so a rule written for
/// `git push` also stops `HUSKY=0 timeout 30 git push`. The peel is the
/// rewrite's own walk over the rewrite's own families
/// ([`families::MATCHING`]), so where both look through a prefix they read the
/// same command behind it, plus the two wrappers RTK looks through without
/// rewriting through. The rewrite also looks through `uv run` and a user's
/// `transparent_prefixes`, which the host does not strip and neither does
/// this.
///
/// The line is drawn at the shell: anything that only runs the next word as
/// the command is peeled, which also takes in `env`, `exec` and `nocorrect`
/// where the host's list stops short. A program's own arguments are not —
/// `git -C . push` stays `git`, as the host documents — since that would
/// mean knowing every program's option grammar.
///
/// An assignment is read wherever it sits, and each word of an assignment run
/// is a reading of its own: `nohup HUSKY=0 git push` makes nohup look for a
/// program named `HUSKY=0`, but a rule naming `git push` stops it all the
/// same. `time` is read both ways, as bash's reserved word and as the program
/// it names in a later stage of a pipeline or under `sh`: the gate is handed
/// segments without knowing where each one stands, and `time -v git push` is
/// `git push` to GNU `time`.
///
/// Deny and ask only. Allow matches past known-safe variables alone, and
/// peeling a wrapper for it would let `timeout 30 <cmd>` inherit `<cmd>`'s
/// allow rule.
pub(crate) fn matching_readings(cmd: &str) -> MatchingReadings<'_> {
    let lex = CompoundLex::new(cmd);
    let Some(whole) = lex.whole() else {
        return MatchingReadings {
            readings: vec![cmd.trim()],
            complete: true,
        };
    };
    let words = whole.words();
    let line = whole.line(&words);
    let text = whole.text;
    let mut readings = vec![whole.as_str()];
    let mut pending = vec![(0, Position::START)];
    let mut visited = HashSet::new();
    while let Some((at, pos)) = pending.pop() {
        if !visited.insert((at, pos)) {
            continue;
        }
        let assigning = Position {
            simple_command: true,
            ..pos
        };
        let program = Position {
            pipeline: false,
            ..assigning
        };
        let positions: &[Position] = if program == assigning {
            &[assigning]
        } else {
            &[assigning, program]
        };
        for &pos in positions {
            let Some(peel) = families::peel(
                &line,
                at,
                families::MATCHING,
                &[],
                pos,
                walker::AssignmentMode::Any,
            )
            .filter(|peel| peel.end < words.len()) else {
                continue;
            };
            let behind = match peel.kind {
                LayerKind::Assignments => at + 1..peel.end + 1,
                _ => peel.end..peel.end + 1,
            };
            for word in behind {
                let Some(cmd) = command_from(&line, word) else {
                    continue;
                };
                let reading = &text[cmd.start()..cmd.end()];
                if readings.contains(&reading) {
                    continue;
                }
                if readings.len() > MAX_MATCHING_PEELS {
                    return MatchingReadings {
                        readings,
                        complete: false,
                    };
                }
                readings.push(reading);
            }
            pending.push((peel.end, peel.next));
        }
    }
    MatchingReadings {
        readings,
        complete: true,
    }
}

/// How many prefixes [`matching_readings`] peels before it stops. Each
/// assignment is one, so the cap sits well above the longest run of
/// variables a line sets before its command; deeper stacks are no command
/// anyone types. Past the cap the command behind them is unread. Where a deny
/// or ask rule exists, the gate answers that with a prompt, or, inside a
/// quoted script with a deny rule, by leaving the decision to the host; never
/// with an allow.
pub(crate) const MAX_MATCHING_PEELS: usize = 32;

/// The command a line runs read every way a deny or ask rule may name it:
/// as written, then after each prefix peeled in turn (`env HUSKY=0 git
/// push` is also `HUSKY=0 git push` and `git push`). A reading need not be
/// a command the shell would run as written — `nohup HUSKY=0 git push` makes
/// nohup look for a program named `HUSKY=0` — so a rule naming it can only
/// make the verdict stricter.
pub(crate) struct MatchingReadings<'a> {
    pub(crate) readings: Vec<&'a str>,
    /// False when the peel stopped at [`MAX_MATCHING_PEELS`] with prefixes
    /// left: the innermost command was not read.
    pub(crate) complete: bool,
}

/// Strip a command prefix with word-boundary check.
/// Returns the remainder of the command after the prefix, or `None` if no match.
///
/// Bash separates words on space, tab and newline alike, and the rule
/// patterns match `[ \t\n]+`, so the boundary here is all three.
///
/// A newline is also a command terminator, so accepting one here would be
/// wrong if it could arrive joining two commands. It cannot, by two separate
/// routes, and both have to hold:
///
/// - `rewrite_lex` hands anything containing a newline to
///   `rewrite_multiline_block`, which splits on the lexer's unquoted newline
///   tokens. A newline surviving that is inside an open quote span, where the
///   byte after a matching prefix is the quote rather than whitespace.
/// - A line ending in an operator is rejoined with the next into one unit,
///   which does carry an unquoted newline. `rewrite_compound` then re-splits
///   on that operator, and the newline is a blank before the following
///   segment's first word, where that segment starts.
fn strip_word_prefix<'a>(cmd: &'a str, prefix: &str) -> Option<&'a str> {
    if cmd == prefix {
        Some("")
    } else if cmd.len() > prefix.len()
        && cmd.starts_with(prefix)
        && cmd[prefix.len()..].starts_with(is_ifs)
    {
        Some(trim_ifs_start(&cmd[prefix.len()..]))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::report::RtkStatus;
    use super::*;
    use crate::core::cmdline::family::Form;
    use crate::core::cmdline::lexer::shell_split;
    use crate::core::test_isolation;

    /// [`Call::reached`] for `cmd` read as the report reads a call.
    fn reaches(cmd: &str) -> Vec<bool> {
        read_call(&JoinedLine::of(cmd), &[], &[]).reached
    }

    fn rewrite_command_no_prefixes(cmd: &str, excluded: &[String]) -> Option<String> {
        super::rewrite_command(cmd, excluded, &[])
    }

    /// Each command of `rows` rewrites to its expected line, or to none.
    #[track_caller]
    fn assert_rewrites(rows: &[(&str, Option<&str>)]) {
        for &(cmd, expected) in rows {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]).as_deref(),
                expected,
                "{cmd:?}"
            );
        }
    }

    /// Each command of `rows` rewrites to its expected line.
    #[track_caller]
    fn assert_rewrites_to(rows: &[(&str, &str)]) {
        for &(cmd, expected) in rows {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]).as_deref(),
                Some(expected),
                "{cmd:?}"
            );
        }
    }

    /// Each of `cmds` is left as written.
    #[track_caller]
    fn assert_left_as_written(cmds: &[&str]) {
        for &cmd in cmds {
            assert_eq!(rewrite_command_no_prefixes(cmd, &[]), None, "{cmd:?}");
        }
    }

    #[test]
    fn ng_build_rewrite_keeps_native_arguments_and_a_narrow_command_scope() {
        assert_eq!(
            rewrite_command_no_prefixes("ng build app --output-path 'dist folder'", &[]),
            Some("rtk ng build app --output-path 'dist folder'".into())
        );
        for command in [
            "ng test",
            "ng serve",
            "ng b",
            "ng builder",
            "ng-build",
            "nginx build",
            "yarn ng build",
            "npm run ng -- build",
            "npx ng build",
            "node_modules/.bin/ng build",
            "./node_modules/.bin/ng build",
            "/opt/bin/ng build",
        ] {
            let rewritten = rewrite_command_no_prefixes(command, &[]);
            assert!(
                !rewritten
                    .as_deref()
                    .is_some_and(|text| text.starts_with("rtk ng ")),
                "{command}: {rewritten:?}"
            );
        }
        assert_eq!(rewrite_command_no_prefixes("ng build | cat", &[]), None);
    }

    #[test]
    fn test_shell_wrapper_positions_match_a_later_pipeline_stage() {
        // The gate is handed `time -v bash -c '…'` alone; the rewrite reads
        // it as the second stage, where `time` is GNU time with its options.
        for (stage, wrapper) in [
            ("time -v bash -c 'git status'", "bash -c 'git status'"),
            ("time -a -o f sh -c 'git status'", "sh -c 'git status'"),
        ] {
            let rewritten = rewrite_command(&format!("echo x | {stage}"), &[], &[]);
            assert!(
                rewritten.is_some_and(|r| r.contains("-c 'rtk git status'")),
                "{stage:?}"
            );
            assert!(
                shell_wrapper_positions(stage, &[]).contains(&wrapper),
                "{stage:?}"
            );
        }
    }

    #[test]
    fn test_matching_readings_read_time_both_ways() {
        for (cmd, reading) in [
            ("time -v git push", "git push"),
            ("time -p time -v git push", "git push"),
            ("time -p git push", "git push"),
            ("FOO=1 time -o out git push", "git push"),
        ] {
            let peeled = matching_readings(cmd);
            assert!(peeled.complete, "{cmd:?}");
            assert!(
                peeled.readings.contains(&reading),
                "{cmd:?}: {:?}",
                peeled.readings
            );
        }
    }

    #[test]
    fn test_shell_wrapper_positions_match_where_the_rewrite_reaches() {
        let prefixes = normalize_transparent_prefixes(&[
            "direnv exec .".to_string(),
            "nice -n 19 ionice".to_string(),
        ]);
        for (cmd, reached) in [
            // Reached only by the fall-through search: `nice`'s own peel
            // leaves `ionice`, and the user prefix is read from `nice`.
            ("nice -n 19 ionice bash -c 'git status'", true),
            ("bash -c 'git status'", true),
            ("env bash -c 'git status'", true),
            ("FOO=1 bash -c 'git status'", true),
            ("env FOO=1 timeout 5 bash -c 'git status'", true),
            ("nice -n 5 bash -c 'git status'", true),
            ("time bash -c 'git status'", true),
            ("nohup sh -c 'git status'", true),
            ("command bash -c 'git status'", true),
            ("exec bash -c 'git status'", true),
            ("uv run bash -c 'git status'", true),
            ("direnv exec . bash -c 'git status'", true),
            ("echo bash -c 'git status'", false),
            ("ssh host bash -c 'git status'", false),
            ("find . -exec bash -c 'git status' \\;", false),
            ("sudo bash -c 'git status'", false),
            ("RTK_DISABLED=1 bash -c 'git status'", false),
            ("docker exec c bash -c 'git status'", false),
        ] {
            let rewritten = rewrite_command(cmd, &[], &prefixes)
                .is_some_and(|rewritten| rewritten.contains("-c 'rtk git status'"));
            let seen = shell_wrapper_positions(cmd, &prefixes)
                .into_iter()
                .any(|position| parse_shell_wrapper(position).is_some());
            assert_eq!(rewritten, reached, "rewrite {cmd:?}");
            assert_eq!(seen, reached, "positions {cmd:?}");
        }
    }

    #[test]
    fn test_shell_wrapper_positions_stop_at_the_command_word() {
        let cmd = format!("echo {}bash -c 'git status'", "a ".repeat(50_000));
        assert_eq!(shell_wrapper_positions(&cmd, &[]), vec![cmd.as_str()]);
        // A wrapper the walk reaches within its depth is a position, and the
        // rewrite rewrites it; one deeper is neither.
        let wrapper = |cmd: &str| {
            shell_wrapper_positions(cmd, &[])
                .into_iter()
                .any(|position| parse_shell_wrapper(position).is_some())
        };
        let reached = format!(
            "{}bash -c 'git status'",
            "command ".repeat(MAX_PREFIX_DEPTH)
        );
        assert!(wrapper(&reached));
        assert!(rewrite_command_no_prefixes(&reached, &[]).is_some());
        let nested = format!("{}bash -c 'git status'", "command ".repeat(15));
        assert!(!wrapper(&nested));
        assert_eq!(rewrite_command_no_prefixes(&nested, &[]), None);
    }

    // Three consumers read the same command line for different purposes: the
    // permission gate (`split_for_permissions`), classification
    // (`split_for_classify`/`split_command_chain`), and the rewrite
    // (`rewrite_compound`'s token walk). They used to disagree about what a
    // command even was, and each disagreement was a bug waiting: a command the
    // gate never saw, a command the report never counted, a command the rewrite
    // glued to a bracket and then failed to match.
    //
    // These tests put all three side by side on one input. Where they agree,
    // that agreement is the point and is asserted. Where they still differ, the
    // difference is named and its reason given — a divergence nobody can state
    // a reason for is a bug.
    mod segmenter_agreement {
        use super::{rewrite_command_no_prefixes, split_command_chain};
        use crate::core::cmdline::lexer::split_for_permissions;

        /// `&` ends a command as surely as `;` does.
        #[test]
        fn background_ampersand_ends_a_command_for_everyone() {
            let cmd = "git status & rm -rf ~";
            assert_eq!(split_for_permissions(cmd), vec!["git status", "rm -rf ~"]);
            assert_eq!(split_command_chain(cmd), vec!["git status", "rm -rf ~"]);
            // `rm -rf ~` has no rtk equivalent, so it is left alone because no
            // rule matches it — not because it was never segmented.
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                Some("rtk git status & rm -rf ~".into())
            );
        }

        /// A subshell runs the commands it wraps, so all three see those
        /// commands. Gluing the bracket to the text beside it used to lose the
        /// first one: `(git status` matched no rule while `cargo build)` did,
        /// so one command of a pair was filtered and the other silently was not.
        #[test]
        fn a_subshell_is_a_boundary_for_everyone() {
            let cmd = "(git status; cargo build)";
            assert_eq!(
                split_for_permissions(cmd),
                vec!["git status", "cargo build"]
            );
            assert_eq!(split_command_chain(cmd), vec!["git status", "cargo build"]);
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                Some("(rtk git status; rtk cargo build)".into())
            );
            // A lone command in a subshell is still a command.
            assert_eq!(
                rewrite_command_no_prefixes("(git status)", &[]),
                Some("(rtk git status)".into())
            );
        }

        /// The one `(` that opens no subshell. A `case` pattern may be written
        /// `(ls)` as readily as `ls)`, and treating that bracket as a subshell
        /// makes the pattern a command position: the rewrite then turns a
        /// one-word pattern into two words, which bash refuses to parse — the
        /// same way `;;` split into `; ;` did in #3197.
        #[test]
        fn a_case_pattern_is_not_a_subshell() {
            for cmd in [
                "case $x in (ls) echo 1;; esac",
                // Every arm re-enters pattern position, not just the first.
                "case $x in a) echo 1;; (ls) echo 2;; esac",
                "case $x in a) echo 1;;& (ls) echo 2;; esac",
                "case $x in a) echo 1;& (ls) echo 2;; esac",
            ] {
                assert_eq!(
                    rewrite_command_no_prefixes(cmd, &[]),
                    None,
                    "a case pattern was rewritten as if it were a subshell: {cmd}"
                );
            }

            // The `)` still ends the pattern, so the arm's own commands are
            // rewritten whether or not the pattern was bracketed.
            assert_eq!(
                rewrite_command_no_prefixes("case a in (a) git status;; esac", &[]),
                Some("case a in (a) rtk git status;; esac".into())
            );
            assert_eq!(
                rewrite_command_no_prefixes("case a in a) git status;; esac", &[]),
                Some("case a in a) rtk git status;; esac".into())
            );

            // `case` is the keyword only in command position, and a real
            // subshell is still a subshell.
            assert_eq!(
                rewrite_command_no_prefixes("echo case; (git status)", &[]),
                Some("echo case; (rtk git status)".into())
            );

            // Nor does the gate or analytics read a subshell there: the gate
            // keeps the pattern in the segment before it, and analytics leaves
            // it out of every segment, so neither reports an `ls` that no shell
            // ever runs.
            let bracketed = "case $x in (ls) echo 1;; esac";
            assert_eq!(
                split_for_permissions(bracketed),
                vec!["case $x in (ls", "echo 1", "esac"]
            );
            assert_eq!(split_command_chain(bracketed), vec!["case $x in", "echo 1"]);
        }

        /// Every stage of a pipeline is a command that ran, and all three see
        /// all of them. What the rewrite then does with a stage is a per-rule
        /// question (`PipelineSafety`) applied after segmentation, not a
        /// disagreement about where the commands are: here only `grep` is safe
        /// to run at the end of a pipe, so only it is taken.
        #[test]
        fn every_pipeline_stage_is_a_command_for_everyone() {
            let cmd = "git status | grep x && cargo build";
            let stages = vec!["git status", "grep x", "cargo build"];
            assert_eq!(split_for_permissions(cmd), stages);
            assert_eq!(split_command_chain(cmd), stages);
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                Some("git status | rtk grep x && rtk cargo build".into())
            );
        }

        /// Divergence, with a reason. The gate cuts a segment at its first
        /// redirect so nothing can ride in behind one; the other two keep it,
        /// because the rewritten line has to reproduce the command's real shape
        /// and the report has to show what was really run. All three still
        /// agree on where one command ends and the next begins.
        #[test]
        fn a_redirect_is_dropped_only_by_the_gate() {
            let cmd = "git status 2>&1 && cargo build";
            assert_eq!(
                split_for_permissions(cmd),
                vec!["git status", "cargo build"]
            );
            assert_eq!(
                split_command_chain(cmd),
                vec!["git status 2>&1", "cargo build"]
            );
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                Some("rtk git status 2>&1 && rtk cargo build".into())
            );
        }

        /// Divergence, with a reason. Classification and the rewrite read a
        /// `[[ … ]]` expression, an arithmetic command and a `case` pattern as
        /// bash does, as no command at all: an `rtk` there breaks the line, and
        /// a report that counts one promises a saving the hook never takes. The
        /// gate keeps its own splitting at every `&&`, `||` and `)`, which can
        /// only check a segment that runs nothing, never leave one unchecked.
        #[test]
        fn the_gate_alone_splits_expressions_and_patterns() {
            // A test expression, an arithmetic command, a case pattern: what the
            // gate splits, what the chain splits, and the rewrite.
            for (cmd, gate, chain, rewritten) in [
                (
                    "[[ -f a || ls ]] && git status",
                    &["[[ -f a", "ls ]]", "git status"][..],
                    &["[[ -f a || ls ]]", "git status"][..],
                    "[[ -f a || ls ]] && rtk git status",
                ),
                (
                    "(( a || ls )) && git status",
                    &["a", "ls", "git status"],
                    &["(( a || ls ))", "git status"],
                    "(( a || ls )) && rtk git status",
                ),
                (
                    "case $x in a) echo esac;; ls) ls;; esac",
                    &["case $x in a", "echo esac", "ls", "ls", "esac"],
                    &["case $x in", "echo esac", "ls"],
                    "case $x in a) echo esac;; ls) rtk ls;; esac",
                ),
            ] {
                assert_eq!(split_for_permissions(cmd), gate, "{cmd:?}");
                assert_eq!(split_command_chain(cmd), chain, "{cmd:?}");
                assert_eq!(
                    rewrite_command_no_prefixes(cmd, &[]).as_deref(),
                    Some(rewritten),
                    "{cmd:?}"
                );
            }
        }

        /// No piece that classification finds inside an expression or a
        /// pattern is a supported command, and an ordinary chain still yields
        /// one supported piece per command.
        #[test]
        fn no_supported_piece_inside_expressions_and_patterns() {
            use super::super::{Classification, classify_command};

            fn supported(cmd: &str) -> Vec<String> {
                split_command_chain(cmd)
                    .into_iter()
                    .filter(|part| {
                        matches!(classify_command(part), Classification::Supported { .. })
                    })
                    .collect()
            }
            for cmd in [
                "[[ -f a || ls ]]",
                "[[ -f a && git status ]]",
                "(( a || b ))",
                "(( a || ls ))",
                "case $x in ls) echo 1;; git|ls) echo 2;; esac",
                "case $x in (ls) echo 1;; esac",
            ] {
                assert_eq!(supported(cmd), Vec::<&str>::new(), "{cmd:?}");
            }
            assert_eq!(supported("ls && git status"), vec!["ls", "git status"]);
        }

        /// Divergence, with a reason. A command inside `$( )` runs, so the gate
        /// descends into it and holds it to the deny rules. The other two stay
        /// out: the text around a substitution is not a command of its own, so
        /// descending would invent a `git log $` nobody ran, and what the
        /// substitution captures is a string the outer command is built from —
        /// filtering it would change that string rather than what reaches
        /// anyone.
        #[test]
        fn only_the_gate_descends_into_a_substitution() {
            let cmd = "git log $(git rev-parse HEAD~1)";
            assert!(
                split_for_permissions(cmd).contains(&"git rev-parse HEAD~1"),
                "the gate has to see a command that runs, wherever it sits"
            );
            assert_eq!(split_command_chain(cmd), vec![cmd]);
            // The outer command is rewritten and the captured one is left
            // exactly as written, which is the whole point of staying out.
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                Some("rtk git log $(git rev-parse HEAD~1)".into())
            );
        }

        /// An operator inside a substitution separates commands whose output
        /// becomes one word of the command being built. Reading it as a
        /// boundary out here rewrites into the captured string, so `echo` would
        /// print a command line nobody wrote.
        #[test]
        fn an_operator_inside_a_substitution_is_not_a_boundary() {
            for cmd in [
                "echo $(git status && git log)",
                "echo $(git status; git log)",
                "echo $(git status || git log)",
                "echo $(git status | grep x)",
            ] {
                assert_eq!(
                    rewrite_command_no_prefixes(cmd, &[]),
                    None,
                    "nothing in {cmd:?} is rewritable from outside the substitution"
                );
                assert_eq!(split_command_chain(cmd), vec![cmd], "{cmd}");
            }
        }

        /// `<( )` and `>( )` serve the outer command the same way `$( )` does,
        /// handing it a file to read instead of text to build with. Reading
        /// only `$` left `diff <(a) <(b)` classified as four commands, two of
        /// them the fragments `diff <` and `<`, and filtered the output that
        /// `diff` was about to compare.
        #[test]
        fn process_substitution_is_a_substitution_too() {
            let cmd = "diff <(git status) <(git log)";
            assert_eq!(split_command_chain(cmd), vec![cmd]);
            // The outer command is taken; what it is about to compare is not.
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                Some("rtk diff <(git status) <(git log)".into())
            );

            let writing = "tee >(cargo build) < in.txt";
            assert_eq!(split_command_chain(writing), vec![writing]);
            assert_eq!(rewrite_command_no_prefixes(writing, &[]), None);
        }

        /// Brackets nest. Counting only the `(` that follows a `$` closed the
        /// substitution one bracket early, so the real closing `)` read as a
        /// boundary and went missing from the segment.
        #[test]
        fn a_bracket_nested_in_a_substitution_still_closes_it() {
            let cmd = "$(cd /tmp && (git status; git log))";
            assert_eq!(split_command_chain(cmd), vec![cmd]);
            assert_eq!(rewrite_command_no_prefixes(cmd, &[]), None);

            // The same nesting, with a command after it that must still be seen.
            let chained = "$(cd /tmp && (git status)) && cargo build";
            assert_eq!(
                split_command_chain(chained),
                vec!["$(cd /tmp && (git status))", "cargo build"]
            );
            assert_eq!(
                rewrite_command_no_prefixes(chained, &[]),
                Some("$(cd /tmp && (git status)) && rtk cargo build".into())
            );

            // A rewritable command after the inner `)` but still inside the
            // substitution. Miscount the nesting and the `&&` reads as a
            // boundary out here, so `git status` is rewritten into the captured
            // text — the only shape where the rewrite side of the count shows.
            assert_eq!(
                rewrite_command_no_prefixes("$( (ls) && git status )", &[]),
                None
            );
        }

        /// Divergence, with a reason. `{` opens a group only at a command
        /// position; anywhere else it is brace expansion, and `ls {a,b}.txt` is
        /// one command. `(` carries no such ambiguity, which is why it became a
        /// boundary and `{` did not. The gate copes by stripping the bracket
        /// before it matches rules, so nothing hides behind one.
        #[test]
        fn a_brace_group_is_not_a_boundary_outside_the_gate() {
            assert_eq!(
                rewrite_command_no_prefixes("ls {a,b}.txt", &[]),
                Some("rtk ls {a,b}.txt".into()),
                "brace expansion is part of the command, not a boundary"
            );
            // The `}` is the group's own syntax, no command of it.
            let cmd = "{ git status; cargo build; }";
            assert_eq!(
                split_command_chain(cmd),
                vec!["{ git status", "cargo build"]
            );
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                Some("{ git status; rtk cargo build; }".into())
            );
        }
    }

    /// Which parts of a line the report counts as commands, and which of them read a pipe.
    mod chain_parts {
        use super::*;

        /// Each part's text, and whether it reads the output of a pipe.
        fn parts_of(cmd: &str) -> Vec<(String, bool)> {
            split_command_chain_parts(&JoinedLine::of(cmd))
                .into_iter()
                .map(|part| (part.text.to_string(), part.consumes_pipe))
                .collect()
        }

        #[test]
        fn a_groups_own_syntax_is_no_command() {
            // A closing word and the redirects after it belong to the group, whose
            // commands are counted inside it.
            for (cmd, expected) in [
                (
                    "{ cargo test; } > test.log 2>&1; tail -20 test.log",
                    &["{ cargo test", "tail -20 test.log"][..],
                ),
                (
                    "while read l; do cargo test; done > out; git log",
                    &["while read l", "do cargo test", "git log"],
                ),
                ("{ { a; } 2>&1; } > f", &["{ { a"]),
                ("if x; then y; fi 2>&1; z", &["if x", "then y", "z"]),
                ("case $x in a) b;; esac < f", &["case $x in", "b"]),
                ("{ a; } > $(mktemp -p /tmp) 2>&1", &["{ a"]),
                ("for f in a; do b; done < list.txt", &["for f in a", "do b"]),
                // A redirect before the command is part of it, and one alone is a
                // command bash runs, behind a reserved word too.
                ("{ > out cargo test; }", &["{ > out cargo test"]),
                (
                    "while x; do 2>/dev/null; done",
                    &["while x", "do 2>/dev/null"],
                ),
                ("> out.log", &["> out.log"]),
            ] {
                assert_eq!(split_command_chain(cmd), expected, "{cmd:?}");
            }
        }

        /// A stage after a pipe reads it, also when what stands in front of the pipe is no
        /// command of its own.
        #[test]
        fn a_stage_after_a_pipe_reads_it() {
            let part = |text: &str, consumes: bool| (text.to_string(), consumes);
            assert_eq!(
                parts_of("a | b | c"),
                [part("a", false), part("b", true), part("c", true)]
            );
            assert_eq!(
                parts_of("{ a; } 2>&1 | b"),
                [part("{ a", false), part("b", true)]
            );
            assert_eq!(parts_of("(a) | b"), [part("a", false), part("b", true)]);
            assert_eq!(
                parts_of("for x in y; do a; done | b; c"),
                [
                    part("for x in y", false),
                    part("do a", false),
                    part("b", true),
                    part("c", false)
                ]
            );
        }

        #[test]
        fn what_follows_a_subshell_is_no_command() {
            assert_eq!(
                split_command_chain("(git status) 2>&1; git log"),
                ["git status", "git log"]
            );
            assert_eq!(
                split_command_chain("(cd x && ls) > out; git status"),
                ["cd x", "ls", "git status"]
            );
            assert_eq!(
                split_command_chain("(a) > out | b && (c) 2>&1"),
                ["a", "b", "c"]
            );
        }

        /// A group a stage after a pipe opens holds commands that all read the pipe, and
        /// the pipeline goes on past it. The `)` of a subshell a pipeline stands in ends it.
        #[test]
        fn a_group_after_a_pipe_holds_stages() {
            let part = |text: &str, consumes: bool| (text.to_string(), consumes);
            for (cmd, expected) in [
                (
                    "git log | (head -5; tail -5)",
                    vec![
                        part("git log", false),
                        part("head -5", true),
                        part("tail -5", true),
                    ],
                ),
                (
                    "cargo build 2>&1 | (grep error || true)",
                    vec![
                        part("cargo build 2>&1", false),
                        part("grep error", true),
                        part("true", true),
                    ],
                ),
                (
                    "cat file | (cd dir && git apply)",
                    vec![
                        part("cat file", false),
                        part("cd dir", true),
                        part("git apply", true),
                    ],
                ),
                (
                    "git status | head -5 | (cat)",
                    vec![
                        part("git status", false),
                        part("head -5", true),
                        part("cat", true),
                    ],
                ),
                (
                    "git log | { head -5; tail -5; }",
                    vec![
                        part("git log", false),
                        part("{ head -5", true),
                        part("tail -5", true),
                    ],
                ),
                (
                    "a | (b; c) 2>&1 | d && e",
                    vec![
                        part("a", false),
                        part("b", true),
                        part("c", true),
                        part("d", true),
                        part("e", false),
                    ],
                ),
                (
                    "a | { b; } | c; d",
                    vec![
                        part("a", false),
                        part("{ b", true),
                        part("c", true),
                        part("d", false),
                    ],
                ),
                (
                    "git log | while read l; do echo; tail -1; done; d",
                    vec![
                        part("git log", false),
                        part("while read l", true),
                        part("do echo", true),
                        part("tail -1", true),
                        part("d", false),
                    ],
                ),
                (
                    "ls | case x in a) cat;; b) tail -1;; esac",
                    vec![
                        part("ls", false),
                        part("case x in", true),
                        part("cat", true),
                        part("tail -1", true),
                    ],
                ),
                (
                    "git log | if true; then tail -1; fi",
                    vec![
                        part("git log", false),
                        part("if true", true),
                        part("then tail -1", true),
                    ],
                ),
                (
                    "git log | for f in a; do tail -1; done | wc -l",
                    vec![
                        part("git log", false),
                        part("for f in a", true),
                        part("do tail -1", true),
                        part("wc -l", true),
                    ],
                ),
                (
                    "a | (b & c); d",
                    vec![
                        part("a", false),
                        part("b", true),
                        part("c", true),
                        part("d", false),
                    ],
                ),
                (
                    "a | (b | c) & d",
                    vec![
                        part("a", false),
                        part("b", true),
                        part("c", true),
                        part("d", false),
                    ],
                ),
                (
                    "(git log | head)",
                    vec![part("git log", false), part("head", true)],
                ),
                (
                    "git log | head; (git diff | tail) && x",
                    vec![
                        part("git log", false),
                        part("head", true),
                        part("git diff", false),
                        part("tail", true),
                        part("x", false),
                    ],
                ),
                // A `{` that is an argument opens nothing.
                (
                    "a | grep { ; b",
                    vec![part("a", false), part("grep {", true), part("b", false)],
                ),
            ] {
                assert_eq!(parts_of(cmd), expected, "{cmd:?}");
            }
        }

        #[test]
        fn a_part_of_reserved_words_alone_is_no_command() {
            assert_eq!(
                split_command_chain("ls | while read c; do\n  echo a; rc=1\ndone; echo done"),
                ["ls", "while read c", "echo a", "rc=1", "echo done"]
            );
            assert_eq!(
                split_command_chain("if x; then y; else z; fi; w"),
                ["if x", "then y", "else z", "w"]
            );
            assert_eq!(
                split_command_chain("case $x in ls) echo 1;; esac"),
                ["case $x in", "echo 1"]
            );
            // A word that is not reserved makes it a command, and a reserved word that
            // is no more than another's argument is no reserved word.
            assert_eq!(
                split_command_chain("echo done; do x"),
                ["echo done", "do x"]
            );
        }

        /// A `case` pattern in a `case` a stage opens belongs to no command, as anywhere.
        #[test]
        fn a_case_pattern_in_a_pipeline_belongs_to_no_command() {
            assert_eq!(
                split_command_chain("ls | case x in a) cat;; esac"),
                ["ls", "case x in", "cat"]
            );
            // Nor is it a stage of its own: the pipeline's last stage is still rewritten.
            for (cmd, rewritten) in [
                (
                    "git log | case x in a) cat;; esac | grep foo",
                    "git log | case x in a) cat;; esac | rtk grep foo",
                ),
                (
                    "git log | case x in a|b) ;; *) cat;; esac | grep foo",
                    "git log | case x in a|b) ;; *) cat;; esac | rtk grep foo",
                ),
            ] {
                assert_eq!(
                    rewrite_command_no_prefixes(cmd, &[]).as_deref(),
                    Some(rewritten),
                    "{cmd:?}"
                );
            }
        }

        /// The name of a function a call defines runs nothing; its body holds commands.
        #[test]
        fn a_functions_body_holds_its_commands() {
            for (cmd, expected) in [
                (
                    "f() { cargo test; }; git log",
                    &["{ cargo test", "git log"][..],
                ),
                (
                    "cargo test\nf() { git status; }",
                    &["cargo test", "{ git status"],
                ),
                (
                    "f() (git status; git log); cargo test",
                    &["git status", "git log", "cargo test"],
                ),
                ("f() { a; } > out; b", &["{ a", "b"]),
                // `function` has no pair, and its body is read as the command it is.
                (
                    "function f { git status; }; git log",
                    &["function f { git status", "git log"],
                ),
            ] {
                assert_eq!(split_command_chain(cmd), expected, "{cmd:?}");
            }
        }

        #[test]
        fn a_backquote_holds_no_boundary() {
            assert_eq!(
                split_command_chain("git log | grep `cat f | head -1`"),
                ["git log", "grep `cat f | head -1`"]
            );
            assert_eq!(
                split_command_chain("echo `a && b | c`; git log"),
                ["echo `a && b | c`", "git log"]
            );
            assert_eq!(
                split_command_chain("a | b `c | d` | e"),
                ["a", "b `c | d`", "e"]
            );
            // A backquote in double quotes is part of its word, and so is a pipe in it.
            assert_eq!(
                split_command_chain("git log | grep \"`cat f | head -1`\""),
                ["git log", "grep \"`cat f | head -1`\""]
            );
            // What a backquote runs, its redirects included, is the command's inside.
            assert_eq!(
                split_command_chain("cargo test `cat f >/dev/null 2>&1; a`"),
                ["cargo test `cat f >/dev/null 2>&1; a`"]
            );
        }

        #[test]
        fn a_substitution_left_open_holds_what_follows_it() {
            assert_eq!(
                split_command_chain("a | b && echo $(c | d"),
                ["a", "b", "echo $(c | d"]
            );
            assert_eq!(
                split_command_chain("a | b $(c | d) | e && f"),
                ["a", "b $(c | d)", "e", "f"]
            );
        }
    }

    mod multiline_blocks {
        use super::rewrite_command_no_prefixes;

        #[test]
        fn test_rewrites_each_line() {
            assert_eq!(
                rewrite_command_no_prefixes("git status\ngit log --oneline -3", &[]),
                Some("rtk git status\nrtk git log --oneline -3".into())
            );
        }

        #[test]
        fn test_preserves_blank_lines_comments_and_indentation() {
            assert_eq!(
                rewrite_command_no_prefixes("git status\n\n# check history\n  git log -3", &[]),
                Some("rtk git status\n\n# check history\n  rtk git log -3".into())
            );
        }

        #[test]
        fn test_compound_line_inside_block() {
            assert_eq!(
                rewrite_command_no_prefixes("cd /tmp && git status\ngrep -rn foo src", &[]),
                Some("cd /tmp && rtk git status\nrtk grep -rn foo src".into())
            );
        }

        #[test]
        fn test_crlf_line_keeps_its_cr_in_the_last_word() {
            // Bash runs `git status\r`: the `\r` is the last byte of `status\r`,
            // a subcommand git does not have, so that line is left alone.
            // Every separator byte is kept.
            assert_eq!(
                rewrite_command_no_prefixes("git status\r\ngit log -3", &[]),
                Some("git status\r\nrtk git log -3".into())
            );
        }

        #[test]
        fn test_newline_inside_quotes_rewrites_as_one_command() {
            // The quoted body is never treated as a command line of its own;
            // the whole thing is one logical command and gets one prefix.
            assert_eq!(
                rewrite_command_no_prefixes("git commit -m \"subject\ngit status in body\"", &[]),
                Some("rtk git commit -m \"subject\ngit status in body\"".into())
            );
            assert_eq!(
                rewrite_command_no_prefixes("git commit -m 'multi\nline\nmessage'", &[]),
                Some("rtk git commit -m 'multi\nline\nmessage'".into())
            );
        }

        #[test]
        fn test_lone_cr_inside_quotes_rewrites_as_one_command() {
            // A `\r` inside quotes is part of the argument, not a line break,
            // so the block is one logical command with a single prefix.
            assert_eq!(
                rewrite_command_no_prefixes("git commit -m 'subject\rin body'", &[]),
                Some("rtk git commit -m 'subject\rin body'".into())
            );
        }

        #[test]
        fn test_lone_cr_is_a_word_byte() {
            // A bare `\r` is not a line break: bash keeps `git` glued to the
            // preceding word, so the first line runs git with a `status\rgit`
            // subcommand and is left alone. Only the `\n` starts a new line.
            assert_eq!(
                rewrite_command_no_prefixes("git status\rgit log\ngit diff", &[]),
                Some("git status\rgit log\nrtk git diff".into())
            );
        }

        #[test]
        fn test_quoted_lone_cr_does_not_bail_out_the_block() {
            // The raw-break parity check counts `\n` only. Counting a quoted
            // lone `\r` too would make the block look like it hid a line from
            // the lexer and send it through unrewritten.
            assert_eq!(
                rewrite_command_no_prefixes("echo 'a\rb'\ngit log -3", &[]),
                Some("echo 'a\rb'\nrtk git log -3".into())
            );
        }

        #[test]
        fn test_unbalanced_swallowed_newline_passes_through() {
            assert_eq!(
                rewrite_command_no_prefixes("git commit -m \"subject\ngit status", &[]),
                None
            );
        }

        #[test]
        fn test_a_hash_inside_a_quoted_expansion_is_no_comment() {
            assert_eq!(
                rewrite_command_no_prefixes("git status \"${x#v}\"; git log \"${#x}\"", &[])
                    .as_deref(),
                Some("rtk git status \"${x#v}\"; rtk git log \"${#x}\"")
            );
        }

        #[test]
        fn test_a_comment_stays_in_the_rewrite() {
            for (cmd, rewritten) in [
                ("git status # note", "rtk git status # note"),
                ("# note\ngit status", "# note\nrtk git status"),
                (
                    "git status # a\ngit diff # b",
                    "rtk git status # a\nrtk git diff # b",
                ),
                ("git status 2>&1 # note", "rtk git status 2>&1 # note"),
                (
                    "git status; git diff # note",
                    "rtk git status; rtk git diff # note",
                ),
                ("golangci-lint run # note", "rtk golangci-lint run # note"),
                (
                    "golangci-lint run ./... # note\ngit diff",
                    "rtk golangci-lint run ./... # note\nrtk git diff",
                ),
            ] {
                assert_eq!(
                    rewrite_command_no_prefixes(cmd, &[]).as_deref(),
                    Some(rewritten),
                    "{cmd:?}"
                );
            }
        }

        #[test]
        fn test_a_comment_opens_no_quote() {
            // The apostrophe is comment text, so the next line is a command.
            assert_eq!(
                rewrite_command_no_prefixes("git status # don't\ngit diff", &[]),
                Some("rtk git status # don't\nrtk git diff".into())
            );
        }

        #[test]
        fn test_a_comment_in_a_later_line_opens_no_quote() {
            assert_eq!(
                rewrite_command_no_prefixes("git log -3\ngit status # don't\ngit diff", &[]),
                Some("rtk git log -3\nrtk git status # don't\nrtk git diff".into())
            );
        }

        #[test]
        fn test_comment_with_balanced_quotes_still_rewrites() {
            // Both apostrophes close before the newline, so the split is safe
            // and the trailing comment rides along untouched.
            assert_eq!(
                rewrite_command_no_prefixes(
                    "git status # isn't it what's expected\ngit log -3",
                    &[]
                ),
                Some("rtk git status # isn't it what's expected\nrtk git log -3".into())
            );
        }

        #[test]
        fn test_arithmetic_spanning_lines_passes_through() {
            // `(( x = ls ))` is arithmetic evaluation; injecting `rtk` before
            // `ls` would splice a command into arithmetic context.
            assert_eq!(rewrite_command_no_prefixes("(( x =\nls ))", &[]), None);
        }

        #[test]
        fn test_array_assignment_spanning_lines_passes_through() {
            // The inner line is an array element, not a command; rewriting it
            // would mutate the array's contents.
            assert_eq!(
                rewrite_command_no_prefixes("arr=(one\ngit status\ntwo)", &[]),
                None
            );
        }

        #[test]
        fn test_a_case_pattern_glued_to_its_in_is_one() {
            assert_eq!(
                rewrite_command_no_prefixes("case x in(a) git status;; esac", &[]).as_deref(),
                Some("case x in(a) rtk git status;; esac")
            );
        }

        #[test]
        fn test_a_bracket_glued_to_a_word_runs_nothing() {
            for cmd in [
                "a[(git status)]",
                "x=a[(git status)]",
                "x=(git status)",
                "echo @(ls)",
            ] {
                assert_eq!(rewrite_command_no_prefixes(cmd, &[]), None, "{cmd:?}");
            }
            assert_eq!(
                rewrite_command_no_prefixes("(git status)", &[]).as_deref(),
                Some("(rtk git status)")
            );
        }

        #[test]
        fn test_the_pid_variable_opens_no_expansion() {
            assert_eq!(
                rewrite_command_no_prefixes("ls $${a;curl u", &[]).as_deref(),
                Some("rtk ls $${a;rtk curl u")
            );
        }

        #[test]
        fn test_a_function_name_is_no_command() {
            for (cmd, expected) in [
                ("ls() { echo; }", None),
                ("ls () { echo; }", None),
                ("ls ( ) { echo; }", None),
                (
                    "ls -l; ls() { echo; }; ls",
                    Some("rtk ls -l; ls() { echo; }; rtk ls"),
                ),
                ("ls() ( echo )\nls -l", Some("ls() ( echo )\nrtk ls -l")),
                (
                    "git status && ls() { echo; }",
                    Some("rtk git status && ls() { echo; }"),
                ),
            ] {
                assert_eq!(
                    rewrite_command_no_prefixes(cmd, &[]).as_deref(),
                    expected,
                    "{cmd:?}"
                );
            }
            let reported: Vec<_> =
                crate::core::cmdline::lexer::split_for_classify("ls() { git status; }; ls")
                    .into_iter()
                    .map(|segment| segment.text)
                    .collect();
            assert_eq!(reported, ["{ git status", "}", "ls"]);
            let reported: Vec<_> =
                crate::core::cmdline::lexer::split_for_classify("git status\nls() { echo; }")
                    .into_iter()
                    .map(|segment| segment.text)
                    .collect();
            assert_eq!(reported, ["git status", "{ echo", "}"]);
        }

        #[test]
        fn test_function_definition_spanning_lines_passes_through() {
            assert_eq!(
                rewrite_command_no_prefixes("foo() {\n  git status\n}", &[]),
                None
            );
        }

        #[test]
        fn test_continuation_operator_behind_comment_passes_through() {
            // Bash continues the pipeline across the newline even though the
            // line ends in comment text; the next line is a pipeline stage,
            // not an independent command.
            assert_eq!(
                rewrite_command_no_prefixes("git log | # keep pipeline\ngrep -f patterns.txt", &[]),
                None
            );
            assert_eq!(
                rewrite_command_no_prefixes("git status && # continue\ngit log -3", &[]),
                None
            );
        }

        #[test]
        fn test_ansi_c_escaped_quote_passes_through() {
            // Inside $'...' bash treats \' as a literal quote that does not
            // close the string, so the second line is string content — the
            // lexer can't see that, so the block forgoes the rewrite.
            assert_eq!(
                rewrite_command_no_prefixes("x=$'foo\\'\ngit status\n'", &[]),
                None
            );
        }

        #[test]
        fn test_ansi_c_without_escaped_quote_still_rewrites() {
            assert_eq!(
                rewrite_command_no_prefixes("echo $'a\\tb'\ngit status", &[]),
                Some("echo $'a\\tb'\nrtk git status".into())
            );
        }

        #[test]
        fn test_balanced_grouping_within_a_line_still_rewrites() {
            // `${HOME}` braces (quoted or not) must not trip the
            // unbalanced-grouping bail.
            assert_eq!(
                rewrite_command_no_prefixes("echo ${HOME}\ngit status", &[]),
                Some("echo ${HOME}\nrtk git status".into())
            );
            assert_eq!(
                rewrite_command_no_prefixes("echo \"${HOME}\"\ngit status", &[]),
                Some("echo \"${HOME}\"\nrtk git status".into())
            );
        }

        #[test]
        fn test_no_rewritable_line_passes_through() {
            assert_eq!(rewrite_command_no_prefixes("echo one\necho two", &[]), None);
        }

        #[test]
        fn test_already_rtk_lines_count_as_unchanged() {
            assert_eq!(
                rewrite_command_no_prefixes("rtk git status\necho done", &[]),
                None
            );
        }

        #[test]
        fn test_mixed_rtk_and_rewritable_line() {
            assert_eq!(
                rewrite_command_no_prefixes("rtk git status\ngit log -3", &[]),
                Some("rtk git status\nrtk git log -3".into())
            );
        }

        #[test]
        fn test_for_loop_block_passes_through() {
            assert_eq!(
                rewrite_command_no_prefixes("for f in a b; do\n  grep -n foo $f\ndone", &[]),
                None
            );
        }

        #[test]
        fn test_if_block_passes_through() {
            assert_eq!(
                rewrite_command_no_prefixes("if [ -d src ]; then\n  git status\nfi", &[]),
                None
            );
        }

        #[test]
        fn test_cross_line_and_list_joins_and_rewrites() {
            assert_eq!(
                rewrite_command_no_prefixes("git status &&\ngit log -3", &[]),
                Some("rtk git status &&\nrtk git log -3".into())
            );
        }

        #[test]
        fn test_cross_line_pipeline_joins_and_rewrites() {
            assert_eq!(
                rewrite_command_no_prefixes("git log |\ngrep feat", &[]),
                Some("git log |\nrtk grep feat".into())
            );
            assert_eq!(
                rewrite_command_no_prefixes("cargo test |&\ngrep FAILED", &[]),
                None
            );
        }

        #[test]
        fn test_cross_line_pipeline_unsafe_final_stage_passes_through() {
            assert_eq!(
                rewrite_command_no_prefixes("git log |\ngrep -f patterns.txt", &[]),
                None
            );
        }

        #[test]
        fn test_mixed_independent_and_continued_lines() {
            assert_eq!(
                rewrite_command_no_prefixes("grep -rn foo src\ngit status &&\ngit log -3", &[]),
                Some("rtk grep -rn foo src\nrtk git status &&\nrtk git log -3".into())
            );
        }

        #[test]
        fn test_blank_line_inside_continuation_joins() {
            assert_eq!(
                rewrite_command_no_prefixes("git status &&\n\ngit log -3", &[]),
                Some("rtk git status &&\n\nrtk git log -3".into())
            );
        }

        #[test]
        fn test_comment_line_inside_continuation_passes_through() {
            assert_eq!(
                rewrite_command_no_prefixes("git status &&\n# note\ngit log -3", &[]),
                None
            );
        }

        #[test]
        fn test_comment_directly_after_operator_passes_through() {
            assert_eq!(
                rewrite_command_no_prefixes("git log |# keep pipeline\ngrep -f patterns.txt", &[]),
                None
            );
        }

        #[test]
        fn test_conditional_expression_spanning_lines_passes_through() {
            assert_eq!(
                rewrite_command_no_prefixes("[[ -f a &&\n-f b ]]\ngit status", &[]),
                None
            );
            assert_eq!(
                rewrite_command_no_prefixes("git status\n[[\n-f a ]]", &[]),
                None
            );
        }

        #[test]
        fn test_balanced_conditional_line_still_rewrites() {
            assert_eq!(
                rewrite_command_no_prefixes("[[ -x foo ]] &&\ngit status", &[]),
                Some("[[ -x foo ]] &&\nrtk git status".into())
            );
        }

        #[test]
        fn test_subshell_spanning_lines_passes_through() {
            assert_eq!(rewrite_command_no_prefixes("(\n  git status\n)", &[]), None);
        }

        #[test]
        fn test_group_spanning_lines_passes_through() {
            assert_eq!(rewrite_command_no_prefixes("{\n  git status\n}", &[]), None);
        }

        #[test]
        fn test_heredoc_block_passes_through() {
            assert_eq!(
                rewrite_command_no_prefixes("git status\ncat <<EOF\nhello\nEOF", &[]),
                None
            );
        }

        #[test]
        fn test_heredoc_split_by_line_continuation_passes_through() {
            assert_eq!(
                rewrite_command_no_prefixes("cat <\\\n<EOF\ngit status\nEOF", &[]),
                None
            );
        }

        #[test]
        fn test_arithmetic_split_by_line_continuation_passes_through() {
            assert_eq!(
                rewrite_command_no_prefixes("echo $(\\\n(1+2))\ngit status", &[]),
                None
            );
        }
    }

    /// [`PipelineAnalysis`] with its token indices turned into byte offsets.
    struct PipelineOffsets {
        end_offset: usize,
        final_stage_start: Option<usize>,
        all_consumers_safe: bool,
    }

    /// The first pipeline [`cut_line`] finds in `cmd`.
    fn analyze_test_pipeline(cmd: &str) -> PipelineOffsets {
        let line = CompoundLex::new(cmd);
        let whole = line.whole().expect("test command must hold a command");
        let read = LineRead::new(&whole);
        let analysis = cut_line(&whole, &read)
            .into_iter()
            .find_map(|cut| match cut {
                Cut::Pipeline(analysis) => Some(analysis),
                Cut::Command(_) => None,
            })
            .expect("test command must contain a pipeline");
        let offset = |i: usize| whole.tokens.get(i).map_or(cmd.len(), |t| t.offset);
        PipelineOffsets {
            end_offset: offset(analysis.end),
            final_stage_start: analysis.final_stage_start.map(offset),
            all_consumers_safe: analysis.all_consumers_safe,
        }
    }

    #[test]
    fn test_analyze_pipeline_finds_final_stage() {
        let cmd = "git log | grep feat | wc -l";
        let analysis = analyze_test_pipeline(cmd);

        assert_eq!(analysis.end_offset, cmd.len());
        assert_eq!(
            cmd[analysis.final_stage_start.unwrap()..analysis.end_offset].trim(),
            "wc -l"
        );
    }

    #[test]
    fn test_analyze_pipeline_rejects_stderr_pipe() {
        for cmd in [
            "cargo test |& grep FAILED",
            "cargo test | grep FAILED |& wc -l",
        ] {
            let analysis = analyze_test_pipeline(cmd);

            assert_eq!(analysis.final_stage_start, None, "{cmd}");
        }
    }

    /// A background `&` ends a pipeline as an operator does, and a pipe or a redirect
    /// after it belongs to the next one.
    #[test]
    fn test_a_pipeline_ends_at_a_background_ampersand() {
        assert_eq!(split_command_chain("a | b & c | d"), ["a", "b", "c", "d"]);
        let cmd = "a | b & c | d";
        let analysis = analyze_test_pipeline(cmd);
        assert_eq!(analysis.end_offset, cmd.find('&').unwrap());
    }

    #[test]
    fn test_analyze_pipeline_rejects_empty_stage() {
        let analysis = analyze_test_pipeline("cargo test | | grep FAILED");

        assert_eq!(analysis.final_stage_start, None);
    }

    #[test]
    fn test_analyze_pipeline_stops_at_next_clause() {
        let cmd = "cargo test | grep FAILED && git status";
        let analysis = analyze_test_pipeline(cmd);
        let next_clause_offset = cmd.find("&&").unwrap();

        assert_eq!(analysis.end_offset, next_clause_offset);
        assert_eq!(
            cmd[analysis.final_stage_start.unwrap()..analysis.end_offset].trim(),
            "grep FAILED"
        );
    }

    #[test]
    fn test_analyze_pipeline_all_consumers_safe() {
        for cmd in ["git log | tail -5", "git log | head | cat"] {
            assert!(analyze_test_pipeline(cmd).all_consumers_safe, "{cmd}");
        }
        for cmd in [
            "git log | wc -l",
            "git log | tail > f",
            "cargo test |& tail",
            "git log | FOO=1 tail",
        ] {
            assert!(!analyze_test_pipeline(cmd).all_consumers_safe, "{cmd}");
        }
    }

    #[test]
    fn test_pipeline_producer_safe_rule_set() {
        let mut safe_rules: Vec<_> = RULES
            .iter()
            .filter(|rule| rule.pipeline_safety.producer_safe())
            .map(|rule| rule.rtk_cmd)
            .collect();
        safe_rules.sort_unstable();
        safe_rules.dedup();

        assert_eq!(
            safe_rules,
            vec![
                "rtk ast-grep",
                "rtk brew",
                "rtk bundle",
                "rtk cargo",
                "rtk composer",
                "rtk df",
                "rtk diff",
                "rtk dotnet",
                "rtk du",
                "rtk ecs",
                "rtk find",
                "rtk git",
                "rtk go",
                "rtk golangci-lint run",
                "rtk grep",
                "rtk hadolint",
                "rtk helm",
                "rtk iptables",
                "rtk lint",
                "rtk liquibase",
                "rtk ls",
                "rtk markdownlint",
                "rtk mix",
                "rtk mvn",
                "rtk mypy",
                "rtk next",
                "rtk paratest",
                "rtk pest",
                "rtk phpstan",
                "rtk phpunit",
                "rtk pint",
                "rtk pio",
                "rtk pip",
                "rtk poetry",
                "rtk pre-commit",
                "rtk prettier",
                "rtk ps",
                "rtk pytest",
                "rtk quarto",
                "rtk rake",
                "rtk rg",
                "rtk rspec",
                "rtk rubocop",
                "rtk ruff",
                "rtk shellcheck",
                "rtk shopify",
                "rtk swift",
                "rtk systemctl",
                "rtk terraform",
                "rtk tofu",
                "rtk tree",
                "rtk trunk",
                "rtk wc",
                "rtk yamllint",
            ]
        );
    }

    #[test]
    fn test_pipeline_final_safe_rule_set() {
        let safe_rules: Vec<_> = RULES
            .iter()
            .filter(|rule| rule.pipeline_safety.final_safe())
            .map(|rule| rule.rtk_cmd)
            .collect();

        assert_eq!(safe_rules, vec!["rtk grep", "rtk rg"]);
    }

    #[test]
    fn test_pipeline_final_search_pattern_file_is_unsafe() {
        for command in [
            "grep -f patterns.txt input.txt",
            "grep -rfpatterns.txt input",
            "grep --file patterns.txt input.txt",
            "grep --file=patterns.txt input.txt",
            "rg -f patterns.txt input.txt",
            "rg --file=patterns.txt input.txt",
        ] {
            assert!(search_uses_pattern_file(&shell_split(command)), "{command}");
        }

        assert!(!search_uses_pattern_file(&shell_split("grep -- -f")));
        assert!(!search_uses_pattern_file(&shell_split("grep -F pattern")));
    }

    #[test]
    fn test_classify_git_status() {
        assert_eq!(
            classify_command("git status"),
            Classification::Supported {
                rule: rule_of("rtk git"),
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_yadm_status() {
        assert_eq!(
            classify_command("yadm status"),
            Classification::Supported {
                rule: rule_of("rtk git"),
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_yadm_diff() {
        assert_eq!(
            classify_command("yadm diff"),
            Classification::Supported {
                rule: rule_of("rtk git"),
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 80.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_rewrite_yadm_status() {
        assert_eq!(
            rewrite_command_no_prefixes("yadm status", &[]),
            Some("rtk git status".to_string())
        );
    }

    #[test]
    fn test_classify_git_diff_cached() {
        assert_eq!(
            classify_command("git diff --cached"),
            Classification::Supported {
                rule: rule_of("rtk git"),
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 80.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_cargo_test_filter() {
        assert_eq!(
            classify_command("cargo test filter::"),
            Classification::Supported {
                rule: rule_of("rtk cargo"),
                rtk_equivalent: "rtk cargo",
                category: "Cargo",
                estimated_savings_pct: 90.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_npx_tsc() {
        assert_eq!(
            classify_command("npx tsc --noEmit"),
            Classification::Supported {
                rule: rule_of("rtk tsc"),
                rtk_equivalent: "rtk tsc",
                category: "Build",
                estimated_savings_pct: 83.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_cat_file() {
        assert_eq!(
            classify_command("cat src/main.rs"),
            Classification::Supported {
                rule: rule_of("rtk read"),
                rtk_equivalent: "rtk read",
                category: "Files",
                estimated_savings_pct: 60.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_cat_redirect_not_supported() {
        // cat > file and cat >> file are writes, not reads — should not be classified as supported
        let write_commands = [
            "cat > /tmp/output.txt",
            "cat >> /tmp/output.txt",
            "cat file.txt > output.txt",
            "cat -n file.txt >> log.txt",
            "head -10 README.md > output.txt",
            "tail -f app.log > /dev/null",
        ];
        for cmd in &write_commands {
            if let Classification::Supported { .. } = classify_command(cmd) {
                panic!("{} should NOT be classified as Supported", cmd)
            }
            // Unsupported or Ignored is fine
        }
    }

    #[test]
    fn test_chain_parts_read_the_lines_of_a_block_as_the_rewrite_does() {
        for (cmd, parts) in [
            ("a; b\nc | d", vec!["a", "b", "c", "d"]),
            ("a\n\nb", vec!["a", "b"]),
            ("a # c\nb", vec!["a # c", "b"]),
            ("# only\na", vec!["a"]),
            ("a &&\n\nb", vec!["a", "b"]),
            ("a 'b\nc'", vec!["a 'b\nc'"]),
            ("[[ a && b ]]\nfoo", vec!["[[ a && b ]]", "foo"]),
            ("printf 'a\rb'\nfoo", vec!["printf 'a\rb'", "foo"]),
            // The `\r` of a CRLF is the last byte of its line, in its last word or its
            // comment: a line of it alone is a command bash runs.
            ("a\r\n\r\nb\r\n", vec!["a\r", "\r", "b\r"]),
            ("a\nb\r\n", vec!["a", "b\r"]),
            ("a\r\nb", vec!["a\r", "b"]),
            ("a # c\r\nb", vec!["a # c\r", "b"]),
            // Comments alone hold no command.
            ("# a\n# b", vec![]),
            ("# a", vec![]),
            ("a; # b", vec!["a"]),
            ("echo `date`\nfoo", vec!["echo `date`", "foo"]),
            // A newline the rewrite joins to the next line separates words, as the
            // rewrite reads it.
            ("echo \\|\nfoo", vec!["echo \\|\nfoo"]),
            // Not line by line: what the rewrite refuses stays one text, as it leaves it.
            // Known limit: the lines of such a block are not counted one by one, though
            // bash runs them so; a block reader on the lexer's nesting would read them.
            ("if a\nthen\nb\nfi", vec!["if a\nthen\nb\nfi"]),
            ("a[1 # 2]=b\nfoo", vec!["a[1 # 2]=b\nfoo"]),
            ("echo `a\nb`\nfoo", vec!["echo `a\nb`\nfoo"]),
            (
                "( cargo build )\ncargo test\ngit log",
                vec!["( cargo build )\ncargo test\ngit log"],
            ),
            (
                "(\ncd x && ls\n) > out\ncargo test",
                vec!["(\ncd x && ls\n) > out\ncargo test"],
            ),
            (
                "while x; do y; done\ngit log",
                vec!["while x; do y; done\ngit log"],
            ),
            (
                "{ cargo build; }\ncargo test",
                vec!["{ cargo build; }\ncargo test"],
            ),
            (
                "git log | (\nhead\n)\ngit status",
                vec!["git log | (\nhead\n)\ngit status"],
            ),
        ] {
            assert_eq!(split_command_chain(cmd), parts, "{cmd:?}");
        }
    }

    #[test]
    fn test_a_line_left_inside_a_backquote_refuses_its_block() {
        assert_eq!(
            rewrite_command_no_prefixes("echo `\ngit status\n`\ngit log", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("git log `a\nb`\ngit status", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("git status\necho `ls\n`", &[]),
            None
        );
        // A backquote that closes on its line, or is escaped, in single quotes or in a
        // comment, is no open substitution.
        for cmd in [
            "echo `date`\ngit status",
            "echo \\`\ngit status",
            "echo '`'\ngit status",
            "ls # it`s\ngit status",
        ] {
            assert!(
                rewrite_command_no_prefixes(cmd, &[])
                    .is_some_and(|out| out.ends_with("rtk git status")),
                "{cmd:?}"
            );
        }
    }

    #[test]
    fn test_a_block_the_rewrite_splits_lines_up_with_its_rewrite() {
        // A CRLF block too: a `\r` in a line's last word keeps its command from every
        // rule, and one in its comment does not.
        assert_eq!(reaches("ls -la\r\nfoo bar\r\n"), [true, false]);
        assert_eq!(reaches("git status\r\ngit log"), [false, true]);
        assert_eq!(reaches("git status # x\r\ngit log"), [true, true]);
        assert_eq!(reaches("git status\nfoo bar\r\n"), [true, false]);
        assert_eq!(
            reaches("git status\nfoo bar\n# c\ngit log"),
            [true, false, true]
        );
    }

    #[test]
    fn test_classify_cd_ignored() {
        assert_eq!(classify_command("cd /tmp"), Classification::Ignored);
    }

    #[test]
    fn test_classify_rtk_already() {
        for cmd in [
            "rtk git status",
            "rtk",
            "rtk\tgit status",
            "'rtk' git status",
            "\\rtk git status",
            "rtk proxy git status",
        ] {
            assert_eq!(classify_command(cmd), Classification::Ignored, "{cmd:?}");
        }
    }

    #[test]
    fn test_classify_echo_ignored() {
        assert_eq!(
            classify_command("echo hello world"),
            Classification::Ignored
        );
    }

    #[test]
    fn test_classify_htop_unsupported() {
        match classify_command("htop -d 10") {
            Classification::Unsupported { base_command } => {
                assert_eq!(base_command, "htop");
            }
            other => panic!("expected Unsupported, got {:?}", other),
        }
    }

    #[test]
    fn test_classify_env_prefix_stripped() {
        for cmd in [
            "GIT_SSH_COMMAND=ssh git push",
            // The program `env`, however it is spelled, as the rewrite reads it.
            "'env' GIT_SSH_COMMAND=ssh git push",
            "\\env git push",
        ] {
            assert_eq!(
                classify_command(cmd),
                Classification::Supported {
                    rule: rule_of("rtk git"),
                    rtk_equivalent: "rtk git",
                    category: "Git",
                    estimated_savings_pct: 70.0,
                    status: RtkStatus::Existing,
                },
                "{cmd}"
            );
        }
    }

    #[test]
    fn test_classify_sudo_not_stripped() {
        // sudo is intentionally not stripped: sudo commands stay unclassified so
        // they pass through unchanged rather than rewriting to a broken `sudo rtk`.
        match classify_command("sudo docker ps") {
            Classification::Unsupported { base_command } => {
                // sudo is not peeled off, so the command is seen as-is (not `docker`).
                assert_eq!(base_command, "sudo docker");
            }
            other => panic!("expected Unsupported, got {:?}", other),
        }
    }

    #[test]
    fn test_classify_cargo_check() {
        assert_eq!(
            classify_command("cargo check"),
            Classification::Supported {
                rule: rule_of("rtk cargo"),
                rtk_equivalent: "rtk cargo",
                category: "Cargo",
                estimated_savings_pct: 80.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_cargo_check_all_targets() {
        assert_eq!(
            classify_command("cargo check --all-targets"),
            Classification::Supported {
                rule: rule_of("rtk cargo"),
                rtk_equivalent: "rtk cargo",
                category: "Cargo",
                estimated_savings_pct: 80.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_cargo_fmt_passthrough() {
        // Passthrough: `cargo fmt` runs unfiltered, so it saves nothing even
        // though the rule's other subcommands do.
        assert_eq!(
            classify_command("cargo fmt"),
            Classification::Supported {
                rule: rule_of("rtk cargo"),
                rtk_equivalent: "rtk cargo",
                category: "Cargo",
                estimated_savings_pct: 0.0,
                status: RtkStatus::Passthrough,
            }
        );
    }

    #[test]
    fn test_classify_cargo_clippy_savings() {
        assert_eq!(
            classify_command("cargo clippy --all-targets"),
            Classification::Supported {
                rule: rule_of("rtk cargo"),
                rtk_equivalent: "rtk cargo",
                category: "Cargo",
                estimated_savings_pct: 80.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_registry_covers_all_cargo_subcommands() {
        // Verify that every CargoCommand variant (Build, Test, Clippy, Check, Fmt)
        // except Other has a matching pattern in the registry
        for subcmd in ["build", "test", "clippy", "check", "fmt"] {
            let cmd = format!("cargo {subcmd}");
            match classify_command(&cmd) {
                Classification::Supported { .. } => {}
                other => panic!("cargo {subcmd} should be Supported, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_registry_covers_all_git_subcommands() {
        // Verify that every GitCommand subcommand has a matching pattern
        for subcmd in [
            "status", "log", "diff", "show", "add", "commit", "push", "pull", "branch", "fetch",
            "stash", "worktree", "ls-tree",
        ] {
            let cmd = format!("git {subcmd}");
            match classify_command(&cmd) {
                Classification::Supported { .. } => {}
                other => panic!("git {subcmd} should be Supported, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_classify_find_not_blocked_by_fi() {
        // Regression: "fi" in IGNORED_PREFIXES used to shadow "find" commands
        // because "find".starts_with("fi") is true. "fi" should only match exactly.
        assert_eq!(
            classify_command("find . -name foo"),
            Classification::Supported {
                rule: rule_of("rtk find"),
                rtk_equivalent: "rtk find",
                category: "Files",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_fi_still_ignored_exact() {
        // Bare "fi" (shell keyword) should still be ignored
        assert_eq!(classify_command("fi"), Classification::Ignored);
    }

    #[test]
    fn test_done_still_ignored_exact() {
        // Bare "done" (shell keyword) should still be ignored
        assert_eq!(classify_command("done"), Classification::Ignored);
    }

    /// A segment whose first word is a bash reserved word is grammar around
    /// commands, never a command of that name, whatever follows the word. The words the
    /// rewrite steps over (`if`, `then`, `do`, `time`, ...) run the command after them,
    /// which is the command the report reads.
    #[test]
    fn test_reserved_word_segments_are_ignored() {
        for (cmd, rtk_equivalent) in [
            ("if git status", "rtk git"),
            ("then\tgit log", "rtk git"),
            ("do git status", "rtk git"),
            ("time cargo test", "rtk cargo"),
            ("time -p cargo test", "rtk cargo"),
        ] {
            assert!(
                matches!(
                    classify_command(cmd),
                    Classification::Supported { rtk_equivalent: found, .. } if found == rtk_equivalent
                ),
                "{cmd:?}"
            );
            assert!(rewrite_command_no_prefixes(cmd, &[]).is_some(), "{cmd:?}");
        }
        for cmd in [
            "elif true",
            "else",
            "fi >/dev/null",
            "case $x in",
            "in a b",
            "esac",
            "for f in a b",
            "select x in a",
            "while true",
            "until false",
            "done < f",
            "function f",
            "coproc git status",
            "[[ -f x ]]",
            "[[(-f x)]]",
            "]]",
            "(( x++ ))",
            "((x>1))",
            "((x || y",
        ] {
            assert_eq!(classify_command(cmd), Classification::Ignored, "{cmd:?}");
        }
        // Quoted, escaped or glued to more text, the word is an ordinary one.
        for cmd in [
            "\"if\" x",
            "\\if x",
            "donex",
            "\"[[\"(x)",
            "\\[[(x)",
            "\"((\" x",
            "\\((x",
            // Two subshells, one inside the other, not an arithmetic command.
            "((ls) )",
        ] {
            assert_ne!(classify_command(cmd), Classification::Ignored, "{cmd:?}");
        }
        // After `|`, `time` is the program `time`, and other reserved words
        // read as they do where a pipeline starts.
        for (cmd, ignored) in [
            ("time cargo test", false),
            ("time -p git status", false),
            ("if git status", true),
            ("[[ -f x ]]", true),
            ("(( x++ ))", true),
        ] {
            assert_eq!(
                classify_command_from(cmd, Position::STAGE) == Classification::Ignored,
                ignored,
                "{cmd:?}"
            );
        }
    }

    #[test]
    fn test_split_chain_and() {
        assert_eq!(split_command_chain("a && b"), vec!["a", "b"]);
    }

    #[test]
    fn test_split_chain_semicolon() {
        assert_eq!(split_command_chain("a ; b"), vec!["a", "b"]);
    }

    /// Every stage is a command the agent ran, so classification sees them
    /// all. Stopping at the first `|` hid the rest from the report (#3683).
    #[test]
    fn test_split_chain_covers_every_pipeline_stage() {
        assert_eq!(split_command_chain("a | b"), vec!["a", "b"]);
        assert_eq!(split_command_chain("a | b | c"), vec!["a", "b", "c"]);
        assert_eq!(
            split_command_chain("a | b && c"),
            vec!["a", "b", "c"],
            "a pipeline followed by another clause"
        );
        // A pipe or an operator inside a substitution belongs to the command it runs.
        assert_eq!(
            split_command_chain("a | b $(c | d) | e"),
            vec!["a", "b $(c | d)", "e"]
        );
        assert_eq!(
            split_command_chain("a | b $(c && d); e"),
            vec!["a", "b $(c && d)", "e"]
        );
        assert_eq!(
            split_command_chain("a | b <(c | d) && e"),
            vec!["a", "b <(c | d)", "e"]
        );
        // A heredoc or arithmetic expansion is still handed over whole.
        assert_eq!(
            split_command_chain("cat <<EOF | wc -l"),
            vec!["cat <<EOF | wc -l"]
        );
    }

    /// Seeing a stage is not the same as being able to rewrite it, and the
    /// report must not promise a saving the hook declines to take.
    #[test]
    fn test_only_the_stages_the_rewriter_takes_are_reached() {
        for (cmd, expected) in [
            // The producer is rewritten; `tail` reads what RTK filtered, so
            // rewriting it too would change what the pipeline prints.
            ("cargo test 2>&1 | tail -1", vec![true, false]),
            // `rtk grep` is pipeline-final safe, so here the consumer is the
            // stage that gets taken and `cargo test` is left feeding it.
            ("cargo test | grep FAILED", vec![false, true]),
            // Separate clauses, each rewritten on its own.
            ("git status && cargo build", vec![true, true]),
            // Nothing RTK handles anywhere in the line.
            ("frobnicate | wibble", vec![false, false]),
            // A stage written across a continuation is still one the rewriter left.
            ("cargo test 2>&1 | tail \\\n -1", vec![true, false]),
            // Already routed through RTK, so there is nothing left to take.
            ("cargo test | rtk grep foo", vec![false, false]),
            // The bypass stops the command carrying it, and the pipeline it
            // feeds goes with it.
            (
                "cargo test | RTK_DISABLED=1 grep FAILED",
                vec![false, false],
            ),
        ] {
            assert_eq!(
                reaches(cmd),
                expected,
                "{cmd:?} rewrites to {:?}",
                rewrite_command_no_prefixes(cmd, &[])
            );
        }
    }

    /// A command that reads a pipe consumes what another command wrote, and the
    /// report treats that differently from one that stands on its own — so the
    /// flag has to follow the `|`, not the position in the chain.
    #[test]
    fn test_only_a_command_after_a_pipe_consumes_one() {
        for (cmd, expected) in [
            ("a | b | c", vec![false, true, true]),
            ("a && b | c ; d", vec![false, false, true, false]),
            ("a || b", vec![false, false]),
            ("a", vec![false]),
            ("cat <<EOF | wc -l", vec![false]),
            ("a |\nb\nc", vec![false, true, false]),
        ] {
            let consumes: Vec<bool> = split_command_chain_parts(&JoinedLine::of(cmd))
                .iter()
                .map(|p| p.consumes_pipe)
                .collect();
            assert_eq!(consumes, expected, "wrong pipe-reading for {cmd:?}");
        }
    }

    /// A call is cut once, for its parts, their readings and their edits: each part of
    /// [`read_call`] has one reading and one flag of each kind, however the line reads, a
    /// call that could not be joined included.
    #[test]
    fn test_a_call_has_one_flag_per_part_it_is_split_into() {
        for cmd in [
            "cargo test | grep FAILED",
            "a && b || c ; d | e",
            "cat <<EOF | wc -l",
            "echo $((1 + 2))",
            "git status",
            "git status\ngit log\n# c\nfrobnicate",
            "git status\na[1 # 2]=b",
            "git status && a[1 # 2]=b",
        ] {
            let line = JoinedLine::of(cmd);
            let call = read_call(&line, &[], &[]);
            let parts = call.parts.len();
            assert_eq!(call.reads.len(), parts, "{cmd:?}");
            assert_eq!(call.reached.len(), parts, "{cmd:?}");
            assert_eq!(call.reached_without_bypass.len(), parts, "{cmd:?}");
        }
    }

    /// The command a part is read at holds every edit the rewrite makes in it: the report reads
    /// the word the rewrite's own decision settles at, behind a layer, a user prefix, a
    /// routable wrapper or a quoted script, with the same exclusions and prefixes.
    #[test]
    fn test_the_command_read_holds_the_edit_of_the_rewrite() {
        let mut edited = 0;
        for (cmd, excluded, prefixes) in [
            ("git status", &[][..], &[][..]),
            ("nice -n 19 ionice git status", &[], &["nice -n 19 ionice"]),
            ("sudo git status && sudo docker ps", &[], &["sudo"]),
            ("chronic git status", &[], &["chronic"]),
            ("docker exec web git status", &[], &["docker exec web"]),
            ("timeout 5 cargo test | tail -1", &[], &[]),
            ("FOO=1 time -p cargo test", &[], &[]),
            ("uv run pytest", &[], &[]),
            ("uv run python x.py", &[], &[]),
            ("uv run env python x.py", &[], &[]),
            ("timeout 5 uv run pytest", &[], &[]),
            ("bash -c 'git status'", &[], &[]),
            ("if true; then git log; fi", &[], &[]),
            ("git status && docker ps\ncat f | grep x", &[], &[]),
            ("cat f.log | grep ERROR", &[], &[]),
            ("command git status; exec cat f", &[], &[]),
            ("git status && cargo test", &["git status"], &[]),
        ] {
            let owned = |texts: &[&str]| texts.iter().map(|t| t.to_string()).collect::<Vec<_>>();
            let excluded = compile_exclude_patterns(&owned(excluded));
            let prefixes = families::user::normalize_transparent_prefixes(&owned(prefixes));
            let line = JoinedLine::of(cmd);
            let call = read_call(&line, &excluded, &prefixes);
            let lex = CompoundLex::new(&line.text);
            let mut rewriter = Rewriter::new(&excluded, &prefixes, 0);
            rewrite_lex(&lex, &call_lines(&lex, &line), &mut rewriter);
            for edit in &rewriter.edits {
                let index = part_at(&call.parts, edit.span.start).expect("a part holds the edit");
                let part = &call.parts[index];
                let command = call.reads[index].command;
                let from = part.start + (command.as_ptr() as usize - part.text.as_ptr() as usize);
                assert!(
                    from <= edit.span.start && edit.span.end <= part.start + part.text.len(),
                    "{cmd:?}: the part {:?} is read at {command:?}, which misses the edit {:?}",
                    part.text,
                    edit.span
                );
                edited += 1;
            }
        }
        assert!(edited >= 15, "the rows make edits: {edited}");
    }

    /// Whatever the decision settles, and when it settles nothing as well (no rule, the
    /// command excluded, a bypass the rewrite refuses), the command a part is read at lies
    /// at or behind every user prefix it peeled: a prefix the text starts with is no
    /// part of the command, and `RTK_DISABLED=` behind it is read as the walk behind the
    /// prefix reads it. The one exception is a walk behind the prefix that stops at no
    /// command (an option, a redirect, grammar): the part is then read from the layer the
    /// prefix's own word opens, as written, like any other layer.
    #[test]
    fn test_the_command_read_lies_behind_every_prefix_the_decision_peeled() {
        let mut checked = 0;
        for prefix in [
            "nice -n 19 ionice",
            "timeout 5",
            "sudo",
            "chronic",
            "docker exec web",
        ] {
            for tail in [
                "git status",
                "frobnicate x",
                "RTK_DISABLED=1 git status",
                "RTK_DISABLED=1 frobnicate x",
                "FOO=1 git status",
                "cat f.log | grep ERROR",
            ] {
                for excluded in [&[][..], &["git"][..], &["frobnicate"][..]] {
                    let owned =
                        |texts: &[&str]| texts.iter().map(|t| t.to_string()).collect::<Vec<_>>();
                    let excluded = compile_exclude_patterns(&owned(excluded));
                    let prefixes =
                        families::user::normalize_transparent_prefixes(&owned(&[prefix]));
                    let cmd = format!("{prefix} {tail}");
                    let line = JoinedLine::of(&cmd);
                    let call = read_call(&line, &excluded, &prefixes);
                    let part = &call.parts[0];
                    let command = call.reads[0].command;
                    let from = command.as_ptr() as usize - part.text.as_ptr() as usize;
                    assert!(
                        from >= prefix.len(),
                        "{cmd:?}: the part is read at {command:?}, which starts in the prefix"
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked >= 90, "{checked}");
        // Several prefixes start inside one command: the read lies behind the one that
        // reaches furthest, whichever layer hosts it.
        for (cmd, prefixes, expected) in [
            (
                "timeout 5 nice -n 19 ionice frobnicate x",
                &["nice -n 19", "timeout 5 nice -n 19 ionice"][..],
                "frobnicate x",
            ),
            (
                "nice -n 19 timeout 5 ionice frobnicate x",
                &["nice -n 19", "timeout 5 ionice"][..],
                "frobnicate x",
            ),
            (
                "nice -n 19 ionice env -i git status",
                &["nice -n 19 ionice"][..],
                "env -i git status",
            ),
            // No command behind the prefix: the part is read as written.
            (
                "nice -n 19 ionice -c3 git status",
                &["nice -n 19 ionice"][..],
                "nice -n 19 ionice -c3 git status",
            ),
            (
                "nice -n 19 ionice >f frobnicate x",
                &["nice -n 19 ionice"][..],
                "nice -n 19 ionice >f frobnicate x",
            ),
            // ... from the prefix's layer, not from the start of the part.
            (
                "nice -n 19 timeout 5 ionice -c3 x",
                &["nice -n 19", "timeout 5 ionice"][..],
                "timeout 5 ionice -c3 x",
            ),
        ] {
            let prefixes = families::user::normalize_transparent_prefixes(
                &prefixes.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
            );
            let line = JoinedLine::of(cmd);
            let call = read_call(&line, &[], &prefixes);
            assert_eq!(call.reads[0].command, expected, "{cmd:?}");
        }
    }

    /// A command is reached when the rewrite made an edit in it, wherever it stands in the
    /// call: its edit is placed by where it falls, not by how many edits came before, so a
    /// command the rewrite passes over, one the report does not count, and the words of a
    /// group between two edited ones do not shift the flags.
    #[test]
    fn test_a_command_is_reached_by_the_edit_made_in_it() {
        for (cmd, parts, expected) in [
            (
                "frobnicate && git status",
                vec!["frobnicate", "git status"],
                vec![false, true],
            ),
            (
                "git status && frobnicate && git log",
                vec!["git status", "frobnicate", "git log"],
                vec![true, false, true],
            ),
            (
                "FOO=1 git status; frobnicate",
                vec!["FOO=1 git status", "frobnicate"],
                vec![true, false],
            ),
            (
                "  frobnicate   &&   git status  ",
                vec!["frobnicate", "git status"],
                vec![false, true],
            ),
            // A group's closing word is no command, and stands between two that are.
            (
                "if true; then git status; fi; frobnicate; git log",
                vec!["if true", "then git status", "frobnicate", "git log"],
                vec![false, true, false, true],
            ),
            (
                "(echo a) git status; git log",
                vec!["echo a", "git log"],
                vec![false, true],
            ),
            (
                "frobnicate\n# comment\ngit status\n\nfrobnicate\ngit log",
                vec!["frobnicate", "git status", "frobnicate", "git log"],
                vec![false, true, false, true],
            ),
            // An edit inside a quoted script is made in the command that runs it.
            (
                "frobnicate && bash -c 'git status' && frobnicate",
                vec!["frobnicate", "bash -c 'git status'", "frobnicate"],
                vec![false, true, false],
            ),
            // The rewrite takes the last stage of a pipeline, or else the first, and
            // none of those between.
            (
                "frobnicate | frobnicate | grep x && frobnicate | frobnicate",
                vec![
                    "frobnicate",
                    "frobnicate",
                    "grep x",
                    "frobnicate",
                    "frobnicate",
                ],
                vec![false, false, true, false, false],
            ),
            (
                "frobnicate | cargo test 2>&1 | tail -1 && git log",
                vec!["frobnicate", "cargo test 2>&1", "tail -1", "git log"],
                vec![false, false, false, true],
            ),
            (
                "git status | cat | head -3",
                vec!["git status", "cat", "head -3"],
                vec![true, false, false],
            ),
        ] {
            let line = JoinedLine::of(cmd);
            let call = read_call(&line, &[], &[]);
            let texts: Vec<&str> = call.parts.iter().map(|part| part.text).collect();
            assert_eq!(texts, parts, "{cmd:?}");
            assert_eq!(
                call.reached,
                expected,
                "{cmd:?} rewrites to {:?}",
                rewrite_command_no_prefixes(cmd, &[])
            );
        }
    }

    /// A call too complex to join is not rewritten, so none of its commands is reached,
    /// although the same command alone would be.
    #[test]
    fn test_a_call_that_cannot_be_joined_reaches_no_command() {
        for (cmd, expected) in [
            ("git status && a[1 # 2]=b", vec![false, false]),
            ("git status\na[1 # 2]=b", vec![false]),
        ] {
            assert_eq!(rewrite_command_no_prefixes(cmd, &[]), None, "{cmd:?}");
            assert_eq!(reaches(cmd), expected, "{cmd:?}");
        }
        assert_eq!(reaches("git status"), [true]);
    }

    /// [`Call::reached`] and [`Call::reached_without_bypass`] for `cmd`, read under
    /// `excluded` and `prefixes`.
    fn reaches_under(cmd: &str, excluded: &[&str], prefixes: &[&str]) -> (Vec<bool>, Vec<bool>) {
        let owned = |texts: &[&str]| texts.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        let excluded = compile_exclude_patterns(&owned(excluded));
        let prefixes = normalize_transparent_prefixes(&owned(prefixes));
        let line = JoinedLine::of(cmd);
        let call = read_call(&line, &excluded, &prefixes);
        (call.reached, call.reached_without_bypass)
    }

    #[track_caller]
    fn assert_reached_without_bypass(rows: &[(&str, &[bool], &[bool])]) {
        for &(cmd, reached, without) in rows {
            assert_eq!(
                reaches_under(cmd, &[], &[]),
                (reached.to_vec(), without.to_vec()),
                "{cmd:?} (reached, reached without the bypass)"
            );
        }
    }

    /// A command whose walk stopped at an `RTK_DISABLED=` run is reached without the bypass
    /// when an edit falls in it once the rewrite is asked again with every such run read
    /// past. A command with no run to read past has nothing to ask: it is as it was.
    #[test]
    fn test_a_bypassed_command_is_reached_when_the_rewrite_edits_it_without_the_bypass() {
        assert_reached_without_bypass(&[
            ("git status", &[true], &[true]),
            ("RTK_DISABLED=1 git status", &[false], &[true]),
            ("RTK_DISABLED=1 frobnicate", &[false], &[false]),
            ("RTK_DISABLED=1; git status", &[false, true], &[false, true]),
            // Every bypassed command is asked at once; the others are as they are.
            (
                "RTK_DISABLED=1 git status && RTK_DISABLED=1 git log",
                &[false, false],
                &[true, true],
            ),
            (
                "RTK_DISABLED=1 git status; git log",
                &[false, true],
                &[true, true],
            ),
            (
                "git status\nRTK_DISABLED=1 cargo test\ngit log",
                &[true, false, true],
                &[true, true, true],
            ),
            // The run is read where the walk meets it, behind a wrapper or an `env`, however
            // the assignment is spelled.
            ("env RTK_DISABLED=1 git status", &[false], &[true]),
            ("timeout 5 env RTK_DISABLED=1 git status", &[false], &[true]),
            ("RTK_DISABLED=1 FOO=1 git status", &[false], &[true]),
            // A rule that only the wrapper's own matches, which a search behind the run
            // finds.
            ("uv run env RTK_DISABLED=1 pytest", &[false], &[true]),
            ("uv run env RTK_DISABLED=1 python x.py", &[false], &[true]),
            ("RTK_DISABLED='1 2' git status", &[false], &[true]),
            ("RTK_DISABLED=$CI git status", &[false], &[true]),
            ("RTK_DISABLED+=1 git status", &[false], &[true]),
            // The walk does not read past `sudo`: there is no run to read past.
            ("sudo RTK_DISABLED=1 docker ps", &[false], &[false]),
            ("RTK_DISABLED=1 sudo docker ps", &[false], &[false]),
            // A call that could not be joined is not rewritten, bypass or no bypass.
            (
                "RTK_DISABLED=1 git status && a[1 # 2]=b",
                &[false, false],
                &[false, false],
            ),
        ]);
    }

    /// The rewrite is asked in the command's own place in the call: a stage at the end of a
    /// pipeline is taken where the rewrite takes it, and a producer is taken only when the
    /// last stage is not, so a command that alone would be rewritten is reached or not as
    /// the call decides.
    #[test]
    fn test_a_bypassed_command_is_asked_in_its_place_in_the_call() {
        assert_reached_without_bypass(&[
            // The producer, which the rewrite takes while the consumer stays raw.
            (
                "RTK_DISABLED=1 cargo test | tail -1",
                &[false, false],
                &[true, false],
            ),
            // The last stage is the one the rewrite takes, so the producer stays raw
            // whether or not it carries the bypass.
            (
                "RTK_DISABLED=1 cat f.log | grep ERROR",
                &[false, true],
                &[false, true],
            ),
            (
                "RTK_DISABLED=1 docker ps | grep web",
                &[false, true],
                &[false, true],
            ),
            // The last stage, when it is one the rewrite takes there.
            (
                "cargo test | RTK_DISABLED=1 grep FAILED",
                &[false, false],
                &[false, true],
            ),
            // `tail` is read where a pipeline ends, and the rewrite leaves it raw.
            (
                "cargo test | RTK_DISABLED=1 tail -n 5 f.log",
                &[false, false],
                &[false, false],
            ),
            (
                "ls | RTK_DISABLED=1 cat f.log",
                &[false, false],
                &[false, false],
            ),
            // A producer is taken only when every consumer is safe, and a bypassed one
            // is not, read past its bypass or not.
            (
                "RTK_DISABLED=1 cargo test | RTK_DISABLED=1 tail -1",
                &[false, false],
                &[false, false],
            ),
            (
                "RTK_DISABLED=1 git log | RTK_DISABLED=1 grep x",
                &[false, false],
                &[false, true],
            ),
            // A stage in the middle is never taken.
            (
                "git status | RTK_DISABLED=1 cat | head -3",
                &[false, false, false],
                &[false, false, false],
            ),
        ]);
    }

    /// With the run read past, `time` is read where the walk stood in front of the run when
    /// the run held nothing but bypass words, and behind an assignment layer when it held
    /// anything else. `RTK_DISABLED=1 time -f %e cargo test` is `time -f %e cargo test`, where
    /// `time` is the reserved word and `-f` the command it runs, which the rewrite leaves
    /// alone; `FOO=1 RTK_DISABLED=1 time -f %e cargo test` is `FOO=1 time -f %e cargo test`,
    /// where `time` is a program with options of its own, which the rewrite takes. Such a
    /// run takes no layer's place in the depth the walk is allowed.
    #[test]
    fn test_the_bypass_is_read_past_as_the_words_that_are_left() {
        assert_reached_without_bypass(&[
            ("RTK_DISABLED=1 time cargo test", &[false], &[true]),
            ("RTK_DISABLED=1 time -f %e cargo test", &[false], &[false]),
            ("RTK_DISABLED+=1 time -f %e cargo test", &[false], &[false]),
            (
                "RTK_DISABLED=1 RTK_DISABLED=0 time -f %e cargo test",
                &[false],
                &[false],
            ),
            (
                "FOO=1 RTK_DISABLED=1 time -f %e cargo test",
                &[false],
                &[true],
            ),
            (
                "RTK_DISABLED=1 FOO=1 time -f %e cargo test",
                &[false],
                &[true],
            ),
            (
                "env RTK_DISABLED=1 time -f %e cargo test",
                &[false],
                &[true],
            ),
        ]);
        let deep = format!(
            "{}RTK_DISABLED=1 git status",
            "time ".repeat(MAX_PREFIX_DEPTH - 1)
        );
        assert_eq!(reaches_under(&deep, &[], &[]).1, [true], "{deep:?}");
    }

    /// A configured exclusion and a transparent prefix are the rewrite's own: the command
    /// is reached without the bypass as it would be without it.
    #[test]
    fn test_a_bypassed_command_is_asked_under_the_users_configuration() {
        let reached =
            |cmd, excluded: &[&str], prefixes: &[&str]| reaches_under(cmd, excluded, prefixes).1;
        assert_eq!(reached("RTK_DISABLED=1 git status", &[], &[]), [true]);
        assert_eq!(
            reached("RTK_DISABLED=1 git status", &["git status"], &[]),
            [false]
        );
        assert_eq!(
            reached("RTK_DISABLED=1 git status", &["^cargo"], &[]),
            [true]
        );
        assert_eq!(
            reached("sudo RTK_DISABLED=1 docker ps", &[], &["sudo"]),
            [true]
        );
        assert_eq!(
            reached("RTK_DISABLED=1 sudo docker ps", &[], &["sudo"]),
            [true]
        );
        assert_eq!(reached("RTK_DISABLED=1 sudo docker ps", &[], &[]), [false]);
        assert_eq!(
            reached("sudo RTK_DISABLED=1 docker ps", &["docker"], &["sudo"]),
            [false]
        );
        // The refusal is a fall-through search's: the first walk stops at `nohup`'s
        // operand, and a walk from the user's prefix meets the run. The bypass is the
        // same, and so is the rewrite without it (`nohup git status`).
        for (cmd, prefix) in [
            ("nohup RTK_DISABLED=1 git status", "nohup"),
            ("docker exec c RTK_DISABLED=1 git status", "docker exec c"),
            ("nice -n 19 nohup RTK_DISABLED=1 git status", "nohup"),
        ] {
            assert!(refused_on_disabled_under(cmd, &[prefix]), "{cmd:?}");
            assert_eq!(reached(cmd, &[], &[prefix]), [true], "{cmd:?}");
        }
    }

    /// Whether the rewrite of `cmd`, under the transparent `prefixes`, refused a command on
    /// `RTK_DISABLED=`.
    fn refused_on_disabled_under(cmd: &str, prefixes: &[&str]) -> bool {
        let prefixes: Vec<String> = prefixes.iter().map(|p| p.to_string()).collect();
        let prefixes = normalize_transparent_prefixes(&prefixes);
        rewrite_line(cmd, &[], &prefixes).disabled
    }

    /// A walk that stops at an `RTK_DISABLED=` run says where the run starts, and one told
    /// to read past it goes on from where the run left it.
    #[test]
    fn test_the_walk_that_stops_at_the_bypass_says_where_the_run_is() {
        let at = |text: &str, at_bypass: AtBypass| {
            let tokens = tokenize(text);
            let words = words(text, &tokens);
            let line = Line {
                text,
                words: &words,
                tokens: &tokens,
            };
            let walk = Walk::run(&line, &[], 0, Position::START, 0, at_bypass);
            let kinds: Vec<LayerKind> = walk.layers.iter().map(|layer| layer.kind).collect();
            (walk.stop, kinds)
        };
        let text = "timeout 5 env RTK_DISABLED=1 git status";
        assert_eq!(
            at(text, AtBypass::Stop),
            (Stop::Disabled(2), vec![LayerKind::ProcessWrapper])
        );
        // Read past it, the run is a layer of its own, and the command is behind it.
        assert_eq!(
            at(text, AtBypass::ReadPast),
            (
                Stop::Command(4),
                vec![LayerKind::ProcessWrapper, LayerKind::Assignments]
            )
        );
        // A run of bypass words alone leaves no layer.
        let text = "RTK_DISABLED=1 time cargo test";
        assert_eq!(at(text, AtBypass::Stop), (Stop::Disabled(0), vec![]));
        assert_eq!(
            at(text, AtBypass::ReadPast),
            (Stop::Command(2), vec![LayerKind::ReservedWord])
        );
    }

    /// Whether the rewrite of `cmd` refused a command on `RTK_DISABLED=`,
    /// which is when #508's warning is printed.
    fn refused_on_disabled(cmd: &str) -> bool {
        rewrite_line(cmd, &[], &[]).disabled
    }

    /// The bypass is per command, so the prefix can sit on any of them — the
    /// warning must not depend on it being the first thing on the line.
    #[test]
    fn test_the_refusal_on_rtk_disabled_is_found_on_any_command() {
        for cmd in [
            "RTK_DISABLED=1 git status",
            "cargo test | RTK_DISABLED=1 grep FAILED",
            "git status && RTK_DISABLED=1 cargo build",
            "git status\nRTK_DISABLED=1 cargo build",
            "timeout 5 env RTK_DISABLED=1 git status",
            "nice -n 5 env RTK_DISABLED=1 git status",
            "RTK_DISABLED+=1 git status",
            "RTK_DISABLED=1 frobnicate --all",
        ] {
            assert!(refused_on_disabled(cmd), "{cmd:?}");
        }
        for (cmd, why) in [
            ("git status", "no marker"),
            ("SOME_VAR=1 git status", "another name"),
            ("XRTK_DISABLED=1 git status", "another name"),
            ("NOTE='set RTK_DISABLED=1 x' git status", "a value"),
            ("env MSG=RTK_DISABLED=1 git status", "a value"),
            ("echo RTK_DISABLED=1", "an argument is not a prefix"),
            (
                "echo \"a\nRTK_DISABLED=1 b\"",
                "a newline inside quotes does not start a command",
            ),
            (
                "cat <<EOF\nRTK_DISABLED=1 b\nEOF",
                "a heredoc body is data, and the line is refused before any walk",
            ),
            ("RTK_DISABLED=1; git status", "a statement of its own"),
            ("timeout 5 RTK_DISABLED=1 git status", "a program's name"),
            ("noglob RTK_DISABLED=1 git status", "a program's name"),
            ("uv run RTK_DISABLED=1 git status", "a program's name"),
            ("RTK_DISABLED=1 git status | wc -l", "no walk reads it"),
        ] {
            assert!(!refused_on_disabled(cmd), "{cmd:?}: {why}");
        }
    }

    /// The bypass stops the command that carries it, not the clause beside it.
    #[test]
    fn test_a_bypass_does_not_stop_a_sibling_clause() {
        assert_eq!(
            reaches("RTK_DISABLED=1 cargo test && git status"),
            vec![false, true]
        );
    }

    #[test]
    fn test_split_single() {
        assert_eq!(split_command_chain("git status"), vec!["git status"]);
    }

    #[test]
    fn test_split_quoted_and() {
        assert_eq!(
            split_command_chain(r#"echo "a && b""#),
            vec![r#"echo "a && b""#]
        );
    }

    #[test]
    fn test_split_heredoc_no_split() {
        let cmd = "cat <<'EOF'\nhello && world\nEOF";
        assert_eq!(split_command_chain(cmd), vec![cmd]);
        // With an fd number in front, its body is no command either.
        let cmd = "cat 0<<EOF\ngit push --force\ngit log\nEOF";
        assert_eq!(split_command_chain(cmd), vec![cmd]);
    }

    #[test]
    fn test_classify_mypy() {
        assert_eq!(
            classify_command("mypy src/"),
            Classification::Supported {
                rule: rule_of("rtk mypy"),
                rtk_equivalent: "rtk mypy",
                category: "Build",
                estimated_savings_pct: 80.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_python_m_mypy() {
        assert_eq!(
            classify_command("python3 -m mypy --strict"),
            Classification::Supported {
                rule: rule_of("rtk mypy"),
                rtk_equivalent: "rtk mypy",
                category: "Build",
                estimated_savings_pct: 80.0,
                status: RtkStatus::Existing,
            }
        );
    }

    // --- rewrite_command tests ---

    #[test]
    fn test_rewrite_git_status() {
        assert_eq!(
            rewrite_command_no_prefixes("git status", &[]),
            Some("rtk git status".into())
        );
    }

    #[test]
    fn test_rewrite_git_checkout() {
        assert_eq!(
            rewrite_command_no_prefixes("git checkout main", &[]),
            Some("rtk git checkout main".into())
        );
    }

    #[test]
    fn test_rewrite_git_log() {
        assert_eq!(
            rewrite_command_no_prefixes("git log -10", &[]),
            Some("rtk git log -10".into())
        );
    }

    // --- git -C <path> support (#555) ---

    #[test]
    fn test_rewrite_git_dash_c_status() {
        assert_eq!(
            rewrite_command_no_prefixes("git -C /path/to/repo status", &[]),
            Some("rtk git -C /path/to/repo status".into())
        );
    }

    #[test]
    fn test_rewrite_git_dash_c_log() {
        assert_eq!(
            rewrite_command_no_prefixes("git -C /tmp/myrepo log --oneline -5", &[]),
            Some("rtk git -C /tmp/myrepo log --oneline -5".into())
        );
    }

    #[test]
    fn test_rewrite_git_dash_c_diff() {
        assert_eq!(
            rewrite_command_no_prefixes("git -C /home/user/project diff --name-only", &[]),
            Some("rtk git -C /home/user/project diff --name-only".into())
        );
    }

    #[test]
    fn test_classify_git_dash_c() {
        let result = classify_command("git -C /tmp status");
        assert!(
            matches!(
                result,
                Classification::Supported {
                    rtk_equivalent: "rtk git",
                    ..
                }
            ),
            "git -C should be classified as supported, got: {:?}",
            result
        );
    }

    // --- pnpm global option stripping (-r / --filter / -w) ---

    #[test]
    fn test_rewrite_pnpm_recursive_install() {
        assert_eq!(
            rewrite_command_no_prefixes("pnpm -r install", &[]),
            Some("rtk pnpm -r install".into())
        );
    }

    #[test]
    fn test_rewrite_pnpm_filter_install() {
        assert_eq!(
            rewrite_command_no_prefixes("pnpm --filter @app install", &[]),
            Some("rtk pnpm --filter @app install".into())
        );
    }

    #[test]
    fn test_rewrite_pnpm_filter_short_install() {
        assert_eq!(
            rewrite_command_no_prefixes("pnpm -F @app install", &[]),
            Some("rtk pnpm -F @app install".into())
        );
    }

    #[test]
    fn test_rewrite_pnpm_filter_eq_install() {
        assert_eq!(
            rewrite_command_no_prefixes("pnpm --filter=@app install", &[]),
            Some("rtk pnpm --filter=@app install".into())
        );
    }

    #[test]
    fn test_rewrite_pnpm_workspace_root_install() {
        assert_eq!(
            rewrite_command_no_prefixes("pnpm -w install", &[]),
            Some("rtk pnpm -w install".into())
        );
    }

    #[test]
    fn test_rewrite_pnpm_recursive_filter_combo() {
        assert_eq!(
            rewrite_command_no_prefixes("pnpm -r --filter @app list", &[]),
            Some("rtk pnpm -r --filter @app list".into())
        );
    }

    // No-regression: bare forms behave exactly as before.
    #[test]
    fn test_rewrite_pnpm_bare_install_unchanged() {
        assert_eq!(
            rewrite_command_no_prefixes("pnpm install", &[]),
            Some("rtk pnpm install".into())
        );
    }

    #[test]
    fn test_rewrite_pnpm_run_build_unchanged() {
        assert_eq!(
            rewrite_command_no_prefixes("pnpm run build", &[]),
            Some("rtk pnpm run build".into())
        );
    }

    // Bare `pnpm build` is still NOT rewritten: it would only hit the passthrough
    // (no output parser), so rewriting it would add false-positive surface for zero
    // savings. Stripping global opts must not change this.
    #[test]
    fn test_rewrite_pnpm_bare_build_none() {
        assert_eq!(rewrite_command_no_prefixes("pnpm build", &[]), None);
    }

    // False-positive guards.
    #[test]
    fn test_rewrite_pnpm_filter_no_subcommand_none() {
        // A filter with no subcommand must not be rewritten.
        assert_eq!(rewrite_command_no_prefixes("pnpm --filter @app", &[]), None);
    }

    #[test]
    fn test_rewrite_pnpm_unknown_flag_not_stripped() {
        // `-x` is not a known global opt → not stripped → no subcommand → None.
        assert_eq!(rewrite_command_no_prefixes("pnpm -x build", &[]), None);
        // Load-bearing case for the fixed-set design: `install` IS a routed
        // subcommand, so if `-x` were stripped this would rewrite to
        // `rtk pnpm -x install`, which reaches clap and dies. Only the fixed
        // allowlist keeps it a safe passthrough (None).
        assert_eq!(rewrite_command_no_prefixes("pnpm -x install", &[]), None);
    }

    #[test]
    fn test_rewrite_pnpm_recursive_lint_safe_noop() {
        // `pnpm lint` classifies as Supported, but the ORIGINAL `pnpm -r lint`
        // matches no lint rewrite-prefix → safe no-op (never a malformed rewrite).
        assert_eq!(rewrite_command_no_prefixes("pnpm -r lint", &[]), None);
    }

    #[test]
    fn test_classify_pnpm_flag_first_tool_stays_unsupported() {
        // #3275 blocker: the strip must not make a tool rule reachable via
        // `pnpm exec`/`pnpm run` classify as Supported — its rewrite matches the
        // original flag-first text and never fires, so a Supported verdict would
        // advertise savings `rtk discover`/`rtk session` can never deliver. These
        // must classify exactly as on develop: Unsupported(pnpm).
        for cmd in [
            "pnpm -r lint",
            "pnpm -r exec eslint .",
            "pnpm --filter @app exec vitest run",
            "pnpm -F web exec playwright test",
            "pnpm -r exec tsc --noEmit",
            "pnpm -w exec next build",
        ] {
            assert!(
                matches!(classify_command(cmd), Classification::Unsupported { .. }),
                "{cmd} must stay Unsupported (rewrite can't fire), got: {:?}",
                classify_command(cmd)
            );
        }
    }

    #[test]
    fn test_classify_pnpm_flag_first_install_still_supported() {
        // The gate keeps everything the PR claims: flag-first forms that route to
        // the `rtk pnpm` rule stay Supported.
        for cmd in [
            "pnpm -r install",
            "pnpm --filter @app list",
            "pnpm -w install",
            "pnpm -r outdated",
        ] {
            assert!(
                matches!(
                    classify_command(cmd),
                    Classification::Supported {
                        rtk_equivalent: "rtk pnpm",
                        ..
                    }
                ),
                "{cmd} must classify as rtk pnpm, got: {:?}",
                classify_command(cmd)
            );
        }
    }

    #[test]
    fn test_rewrite_pnpm_extra_whitespace() {
        // Extra spaces before the global flag must not skip the strip
        // (`PNPM_GLOBAL_OPT` is `^`-anchored, so the slice is trimmed first).
        assert_eq!(
            rewrite_command_no_prefixes("pnpm  -r  install", &[]),
            Some("rtk pnpm -r  install".into())
        );
    }

    #[test]
    fn test_pnpm_tab_separator_no_classify_rewrite_divergence() {
        // The global-option strip gates on a literal `pnpm `, so a tab-separated
        // `pnpm` carrying one is never classified into a shape the rewrite
        // declines — both sides say no, which is what #3275 is about.
        let cmd = "pnpm\t-r install";
        assert!(
            matches!(classify_command(cmd), Classification::Unsupported { .. }),
            "tab-separated pnpm must stay Unsupported, got: {:?}",
            classify_command(cmd)
        );
        assert_eq!(rewrite_command_no_prefixes(cmd, &[]), None);

        // With no global option to strip there is nothing to disagree about, and
        // a tab separates a command from its prefix like any other blank.
        assert_eq!(
            rewrite_command_no_prefixes("pnpm\tinstall", &[]),
            Some("rtk pnpm install".into())
        );
    }

    #[test]
    fn test_rewrite_cargo_test() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test", &[]),
            Some("rtk cargo test".into())
        );
    }

    #[test]
    fn test_classify_ctest() {
        assert_eq!(
            classify_command("ctest -R smoke --output-on-failure"),
            Classification::Supported {
                rule: rule_of("rtk ctest"),
                rtk_equivalent: "rtk ctest",
                category: "Tests",
                estimated_savings_pct: 80.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_rewrite_ctest() {
        assert_eq!(
            rewrite_command_no_prefixes("ctest -R smoke --output-on-failure", &[]),
            Some("rtk ctest -R smoke --output-on-failure".into())
        );
    }

    #[test]
    fn test_rewrite_dotnet_subcommands() {
        for sub in ["build", "restore"] {
            assert_eq!(
                rewrite_command_no_prefixes(&format!("dotnet {}", sub), &[]),
                Some(format!("rtk dotnet {}", sub)),
                "dotnet {} should rewrite",
                sub
            );
        }
        // Trailing args are preserved (the \b stops at the subcommand).
        assert_eq!(
            rewrite_command_no_prefixes("dotnet restore --force", &[]),
            Some("rtk dotnet restore --force".into())
        );
        // `rtk dotnet test` and `rtk dotnet format` change what the native
        // command does (#4603, #4602), so they are not routed until fixed.
        assert_eq!(rewrite_command_no_prefixes("dotnet test", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("dotnet format", &[]), None);
        // Subcommands without a proxy must NOT be rewritten.
        assert_eq!(rewrite_command_no_prefixes("dotnet publish", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("dotnet run", &[]), None);
        // Word boundary guards against false prefixes.
        assert_eq!(rewrite_command_no_prefixes("dotnet builder", &[]), None);
    }

    #[test]
    fn test_rewrite_compound_and() {
        assert_eq!(
            rewrite_command_no_prefixes("git add . && cargo test", &[]),
            Some("rtk git add . && rtk cargo test".into())
        );
    }

    #[test]
    fn test_rewrite_compound_three_segments() {
        assert_eq!(
            rewrite_command_no_prefixes(
                "cargo fmt --all && cargo clippy --all-targets && cargo test",
                &[]
            ),
            Some("rtk cargo fmt --all && rtk cargo clippy --all-targets && rtk cargo test".into())
        );
    }

    #[test]
    fn test_rewrite_already_rtk() {
        assert_eq!(
            rewrite_command_no_prefixes("rtk git status", &[]),
            Some("rtk git status".into())
        );
    }

    /// `rtk` is recognised as the first word, however bash ends that word and
    /// quotes or escapes it, and only an unquoted operator makes the line more
    /// than that one command.
    #[test]
    fn test_rewrite_already_rtk_reads_words_and_operators() {
        for cmd in [
            "rtk",
            "rtk\tls",
            "rtk  git status",
            "rtk\tgit\tstatus",
            "rtk grep 'a|b' src",
            "rtk git commit -m \"a && b; c & d\"",
            "rtk grep a\\|b src",
            "'rtk' git status",
            "\"rtk\" git status",
            "\\rtk git status",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                Some(cmd.to_string()),
                "{cmd:?}"
            );
        }
        for cmd in ["rtkx ls", "rtk\x0bls", "rtk\rls"] {
            assert_ne!(
                rewrite_command_no_prefixes(cmd, &[]),
                Some(cmd.to_string()),
                "{cmd:?}"
            );
        }
    }

    /// A command joined to a leading `rtk` command is rewritten whatever blanks
    /// sit around the operator: tabs, several spaces, or none.
    #[test]
    fn test_rewrite_after_rtk_for_every_operator_spacing() {
        for gap in ["", " ", "  ", "\t", " \t"] {
            for op in ["&&", "||", ";", "&"] {
                let cmd = format!("rtk git status{gap}{op}{gap}git log");
                assert_eq!(
                    rewrite_command_no_prefixes(&cmd, &[]),
                    Some(format!("rtk git status{gap}{op}{gap}rtk git log")),
                    "{cmd:?}"
                );
            }
            let cmd = format!("rtk ls{gap}|{gap}grep x");
            assert_eq!(
                rewrite_command_no_prefixes(&cmd, &[]),
                Some(format!("rtk ls{gap}|{gap}rtk grep x")),
                "{cmd:?}"
            );
        }
        assert_rewrites_to(&[
            ("rtk git status &git log", "rtk git status &rtk git log"),
            ("rtk git status& git log", "rtk git status& rtk git log"),
            (
                "\\rtk git status && git log",
                "\\rtk git status && rtk git log",
            ),
            (
                "git log && 'rtk' git status",
                "rtk git log && 'rtk' git status",
            ),
        ]);
    }

    #[test]
    fn test_rewrite_background_single_amp() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test & git status", &[]),
            Some("rtk cargo test & rtk git status".into())
        );
    }

    #[test]
    fn test_rewrite_background_unsupported_right() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test & htop", &[]),
            Some("rtk cargo test & htop".into())
        );
    }

    #[test]
    fn test_rewrite_background_does_not_affect_double_amp() {
        // `&&` must still work after adding `&` support
        assert_eq!(
            rewrite_command_no_prefixes("cargo test && git status", &[]),
            Some("rtk cargo test && rtk git status".into())
        );
    }

    #[test]
    fn test_rewrite_unsupported_returns_none() {
        assert_eq!(rewrite_command_no_prefixes("htop", &[]), None);
    }

    #[test]
    fn test_rewrite_ignored_cd() {
        assert_eq!(rewrite_command_no_prefixes("cd /tmp", &[]), None);
    }

    #[test]
    fn test_rewrite_toml_orphan_jj() {
        assert_eq!(
            rewrite_command_no_prefixes("jj log", &[]),
            Some("rtk jj log".into())
        );
        // #5132: diff-bearing `jj log` flags bypass the 30-line cap and stay unrewritten.
        for cmd in [
            "jj log -p -r 'all()'",
            "jj log -s -r 'all()'",
            "jj log --stat -r 'all()'",
            "jj log --summary -r 'all()'",
            "jj log --git",
            "jj log --patch",
        ] {
            assert_eq!(rewrite_command_no_prefixes(cmd, &[]), None, "{cmd:?}");
        }
    }

    #[test]
    fn test_rewrite_toml_orphan_jq() {
        assert_eq!(
            rewrite_command_no_prefixes("jq .", &[]),
            Some("rtk jq .".into())
        );
    }

    #[test]
    fn test_rewrite_toml_orphan_just() {
        assert_eq!(
            rewrite_command_no_prefixes("just build", &[]),
            Some("rtk just build".into())
        );
    }

    #[test]
    fn test_rewrite_toml_absolute_path() {
        assert_eq!(
            rewrite_command_no_prefixes("/usr/bin/jj log", &[]),
            Some("rtk /usr/bin/jj log".into())
        );
    }

    #[test]
    fn test_rewrite_toml_redirect_suffix_preserved() {
        assert_eq!(
            rewrite_command_no_prefixes("jj log 2>&1", &[]),
            Some("rtk jj log 2>&1".into())
        );
    }

    #[test]
    fn test_rewrite_toml_pipe_rewrites_only_safe_final() {
        assert_eq!(
            rewrite_command_no_prefixes("jj log | grep change", &[]),
            Some("jj log | rtk grep change".into())
        );
    }

    #[test]
    fn test_rewrite_toml_compound() {
        assert_eq!(
            rewrite_command_no_prefixes("jj log && jq .", &[]),
            Some("rtk jj log && rtk jq .".into())
        );
        // #5132: the jj filter covers log only, so `jj diff` is left as is.
        assert_eq!(
            rewrite_command_no_prefixes("jj diff && jq .", &[]),
            Some("jj diff && rtk jq .".into())
        );
    }

    #[test]
    fn test_rewrite_toml_env_prefix() {
        assert_eq!(
            rewrite_command_no_prefixes("FOO=bar jj log", &[]),
            Some("FOO=bar rtk jj log".into())
        );
    }

    #[test]
    fn test_rewrite_toml_respects_exclude() {
        let excluded = vec!["jj".to_string()];
        assert_eq!(rewrite_command_no_prefixes("jj log", &excluded), None);
    }

    #[test]
    fn test_rewrite_toml_exclude_matches_absolute_path() {
        let excluded = vec!["jj".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("/usr/bin/jj log", &excluded),
            None
        );
    }

    #[test]
    fn test_rewrite_toml_unknown_command_still_none() {
        assert_eq!(rewrite_command_no_prefixes("frobnicate xyz", &[]), None);
    }

    #[test]
    fn test_rewrite_with_env_prefix() {
        assert_eq!(
            rewrite_command_no_prefixes("GIT_SSH_COMMAND=ssh git push", &[]),
            Some("GIT_SSH_COMMAND=ssh rtk git push".into())
        );
    }

    #[test]
    fn test_rewrite_tsc() {
        let commands = vec![
            "npm exec tsc",
            "npm rum tsc",
            "npm run tsc",
            "npm run-script tsc",
            "npm urn tsc",
            "npm x tsc",
            "pnpm dlx tsc",
            "pnpm exec tsc",
            "pnpm run tsc",
            "pnpm run-script tsc",
            "npm tsc",
            "npx tsc",
            "pnpm tsc",
            "pnpx tsc",
            "tsc",
        ];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(&format!("{command} --noEmit"), &[]),
                Some("rtk tsc --noEmit".into()),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_cat_file() {
        assert_eq!(
            rewrite_command_no_prefixes("cat src/main.rs", &[]),
            Some("rtk read src/main.rs".into())
        );
    }

    #[test]
    fn test_rewrite_cat_with_incompatible_flags_skipped() {
        // cat flags with different semantics than rtk read — skip rewrite
        assert_eq!(rewrite_command_no_prefixes("cat -A file.cpp", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("cat -v file.txt", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("cat -e file.txt", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("cat -t file.txt", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("cat -s file.txt", &[]), None);
        assert_eq!(
            rewrite_command_no_prefixes("cat --show-all file.txt", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_cat_with_compatible_flags() {
        // cat -n (line numbers) maps to rtk read -n — allow rewrite
        assert_eq!(
            rewrite_command_no_prefixes("cat -n file.txt", &[]),
            Some("rtk read -n file.txt".into())
        );
    }

    /// `cat`'s options are read as `cat` receives them: wherever they sit, however
    /// they are quoted, and after a tab as after a space.
    #[test]
    fn test_rewrite_cat_options_are_read_as_cat_receives_them() {
        assert_left_as_written(&[
            "cat\t-A f",
            "cat f -A",
            "cat '-A' f",
            "cat -nA f",
            "cat -- f",
            "cat --number f",
            "cat\t>out f",
            "cat -n",
        ]);
        assert_rewrites_to(&[
            ("cat\t-n f", "rtk read -n f"),
            ("cat -n\tf", "rtk read -n\tf"),
            ("cat f -n", "rtk read f -n"),
        ]);
    }

    /// `head` and `tail` are recognised by their first word, which a tab ends as
    /// a space does, so the line-range rewrite applies to both spellings.
    #[test]
    fn test_rewrite_head_tail_after_a_tab() {
        assert_rewrites(&[
            ("tail\t-n 5 f", Some("rtk read f --tail-lines 5")),
            (
                "head\t-3 file.txt",
                Some("rtk read file.txt --head-lines 3"),
            ),
            ("head\tfile.txt", Some("rtk read file.txt --head-lines 10")),
            ("tail\t-n 5 a b", None),
            ("tail\t-f log", None),
        ]);
    }

    /// A command ends where its last word does, and an escaped blank is part of
    /// that word: bash reads `cat f\ ` as the file `f␠` and `head\ ` as the
    /// program `head␠`. The rewrite keeps the blank, and a stage whose program is
    /// `head␠` is no known consumer, so the producer in front of it stays too.
    #[test]
    fn test_an_escaped_trailing_blank_stays_in_its_word() {
        assert_rewrites(&[
            ("cat f\\ ", Some("rtk read f\\ ")),
            ("cat f\\\t", Some("rtk read f\\\t")),
            ("cat f\\  ", Some("rtk read f\\ ")),
            ("FOO=1 cat f\\ ", Some("FOO=1 rtk read f\\ ")),
            ("nice cat f\\ ", Some("nice rtk read f\\ ")),
            (
                "git status && cat f\\ ",
                Some("rtk git status && rtk read f\\ "),
            ),
            ("git log | grep x\\ ", Some("git log | rtk grep x\\ ")),
            ("ls\n  cat f\\ ", Some("rtk ls\n  rtk read f\\ ")),
            ("git log | head\\ ", None),
            ("golangci-lint run f\\ ", Some("rtk golangci-lint run f\\ ")),
            ("cat 'f '", Some("rtk read 'f '")),
        ]);
    }

    #[test]
    fn test_rewrite_rg_pattern() {
        assert_eq!(
            rewrite_command_no_prefixes("rg \"fn main\"", &[]),
            Some("rtk rg \"fn main\"".into())
        );
    }

    /// `;;`, `;&` and `;;&` terminate a `case` arm. The rewrite rebuilds the
    /// text around each operator it splits on, so a terminator that lexes as
    /// two operators comes back as `; ;` — which bash rejects — or as `; &`,
    /// which runs the arm in the background instead of falling through.
    #[test]
    fn test_case_terminators_survive_a_rewrite() {
        for (cmd, expected) in [
            (
                "ls /tmp; case x in a) echo 1;; *) echo 2;; esac",
                "rtk ls /tmp; case x in a) echo 1;; *) echo 2;; esac",
            ),
            (
                "ls /tmp; case x in a) echo 1;& *) echo 2;; esac",
                "rtk ls /tmp; case x in a) echo 1;& *) echo 2;; esac",
            ),
            (
                "ls /tmp; case x in a) echo 1;;& *) echo 2;; esac",
                "rtk ls /tmp; case x in a) echo 1;;& *) echo 2;; esac",
            ),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]).as_deref(),
                Some(expected),
                "case terminator was not preserved: {cmd}"
            );
        }
    }

    /// A `case` reached through a block keyword is the shape this was reported
    /// from, and it is not the shape above: there the rewritable command comes
    /// first and the `case` trails it, here the `case` is passed over on the
    /// way to the command. Both have to keep their terminators, so both are
    /// pinned, and `while`/`until` are here because they broke the same way.
    #[test]
    fn test_case_terminators_survive_inside_a_block() {
        for (cmd, expected) in [
            (
                "for f in a.mjs b.test.mjs; do case \"$f\" in *.test.mjs) continue;; esac; grep -q x README.md || echo miss; done",
                "for f in a.mjs b.test.mjs; do case \"$f\" in *.test.mjs) continue;; esac; rtk grep -q x README.md || echo miss; done",
            ),
            (
                "case x in x) echo A;; esac; ls /tmp",
                "case x in x) echo A;; esac; rtk ls /tmp",
            ),
            (
                "if true; then case x in x) echo a;; esac; ls /tmp; fi",
                "if true; then case x in x) echo a;; esac; rtk ls /tmp; fi",
            ),
            (
                "while read -r l; do case \"$l\" in a) continue;; esac; ls /tmp; done",
                "while read -r l; do case \"$l\" in a) continue;; esac; rtk ls /tmp; done",
            ),
            (
                "until false; do case x in a) break;; esac; ls /tmp; done",
                "until false; do case x in a) break;; esac; rtk ls /tmp; done",
            ),
            // A function body is a block too, and `f()` is the one place a
            // `()` pair defines rather than groups.
            (
                "f() { case x in x) echo a;; esac; }; f; ls /tmp",
                "f() { case x in x) echo a;; esac; }; f; rtk ls /tmp",
            ),
            (
                "f () { case x in x) echo a;; esac; }; f; ls /tmp",
                "f () { case x in x) echo a;; esac; }; f; rtk ls /tmp",
            ),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]).as_deref(),
                Some(expected),
                "case terminator was not preserved: {cmd}"
            );
        }
    }

    /// Inside `[[ … ]]` nothing is a command: `&&`, `||`, `(` and `)` there
    /// are operators of the expression, so the rewrite never puts `rtk`
    /// inside one, wherever the `[[` sits and whatever the expression holds.
    #[test]
    fn test_rewrite_reads_a_test_expression_as_one_command() {
        assert_rewrites(&[
            ("[[ -f a || ls ]]", None),
            ("[[ -f a || ls ]] && ls", Some("[[ -f a || ls ]] && rtk ls")),
            (
                "[[ ( -f a || ls ) && -e c ]] || git status",
                Some("[[ ( -f a || ls ) && -e c ]] || rtk git status"),
            ),
            ("if [[ -f a || ls ]]; then :; fi", None),
            ("while [[ -f a && ls ]]; do :; done", None),
            (
                "ls && [[ -f a || ls ]] && git status",
                Some("rtk ls && [[ -f a || ls ]] && rtk git status"),
            ),
            (
                "time [[ -f a || ls ]] && ls",
                Some("time [[ -f a || ls ]] && rtk ls"),
            ),
            // `time`'s options `-p` and `--` leave `[[` in command position.
            (
                "time -p [[ -f a || ls ]] && ls",
                Some("time -p [[ -f a || ls ]] && rtk ls"),
            ),
            ("time -- [[ -f a || ls ]]", None),
            (
                "time -p -- [[ -f a || ls ]] && ls",
                Some("time -p -- [[ -f a || ls ]] && rtk ls"),
            ),
            // Anything else after `time` is a command, and `[[` its argument.
            (
                "time -- -p [[ -f a || ls ]]",
                Some("time -- -p [[ -f a || rtk ls ]]"),
            ),
            (
                "time \"-p\" [[ -f a || ls ]]",
                Some("time \"-p\" [[ -f a || rtk ls ]]"),
            ),
            (
                "[[ $x =~ a||ls ]] && ls",
                Some("[[ $x =~ a||ls ]] && rtk ls"),
            ),
            (
                "[[ $x =~ ^(ls)+$ ]] || ls",
                Some("[[ $x =~ ^(ls)+$ ]] || rtk ls"),
            ),
            (
                "ls | [[ -f a || ls ]] && git status",
                Some("ls | [[ -f a || ls ]] && rtk git status"),
            ),
            // `*]]` is one word, so it does not close the expression.
            (
                "[[ $x == *]] || ls ]] && ls",
                Some("[[ $x == *]] || ls ]] && rtk ls"),
            ),
            // With no `]]`, the rest of the line is the expression.
            ("[[ -f a || ls", None),
            ("[[ -f a && ls; git status", None),
            // Where `[[` is not in command position it is an ordinary word,
            // and `||` separates commands.
            ("echo [[ -f a || ls ]]", Some("echo [[ -f a || rtk ls ]]")),
            ("a=1 [[ -f a || ls ]]", Some("a=1 [[ -f a || rtk ls ]]")),
            ("\"[[\" -f a || ls ]]", Some("\"[[\" -f a || rtk ls ]]")),
        ]);
    }

    /// An arithmetic command `(( … ))` runs no command: `||`, `&&`, `;` and
    /// the brackets inside it belong to its expression, so the rewrite never
    /// puts `rtk` inside one.
    #[test]
    fn test_rewrite_reads_an_arithmetic_command_as_one_command() {
        assert_rewrites(&[
            ("(( ls || x ))", None),
            ("((ls||x)) && ls", Some("((ls||x)) && rtk ls")),
            (
                "ls && (( ls++ )) || git status",
                Some("rtk ls && (( ls++ )) || rtk git status"),
            ),
            ("time -p (( ls )) && ls", Some("time -p (( ls )) && rtk ls")),
            ("if (( ls || x )); then :; fi", None),
            (
                "case $x in a) (( ls )) || ls;; esac",
                Some("case $x in a) (( ls )) || rtk ls;; esac"),
            ),
            ("( (( ls )) && ls )", Some("( (( ls )) && rtk ls )")),
            (
                "(( ( ls ) || ( x ) )) && ls",
                Some("(( ( ls ) || ( x ) )) && rtk ls"),
            ),
            (
                "(( ls = \"x)\" )) || ls",
                Some("(( ls = \"x)\" )) || rtk ls"),
            ),
            ("coproc (( ls ))", None),
            // No `)` right after the one that closes the second `(`: two
            // subshells, whose commands are rewritten.
            ("((ls) )", Some("((rtk ls) )")),
            ("((ls); (git status))", Some("((rtk ls); (rtk git status))")),
            ("((ls) || (ls))", Some("((rtk ls) || (rtk ls))")),
            // With no `)` to close the second `(`, the rest of the line is the
            // expression.
            ("(( ls || x", None),
            ("(( ls || x; git status", None),
        ]);
    }

    /// After a compound command's last word, and after the name of a `for`,
    /// `select` or `coproc`, bash reads a reserved word, so the `then` or `do`
    /// there is one and the `[[ ]]` or `(( ))` behind it runs no command.
    #[test]
    fn test_rewrite_reads_a_reserved_word_after_a_closer() {
        assert_rewrites(&[
            ("for x do [[ -f a || ls ]]; done", None),
            ("select x do [[ -f a || ls ]]; done", None),
            ("if (true) then [[ -f a || ls ]]; fi", None),
            ("if [[ b ]] then [[ -f a || ls ]]; fi", None),
            ("while (( 0 )) do [[ -f a || ls ]]; done", None),
            ("coproc NAME [[ -f a || ls ]]", None),
            ("for x do (( ls || x )); done", None),
            ("if (true) then (( ls || x )); fi", None),
            (
                "for x do [[ -f a || ls ]] && ls; done",
                Some("for x do [[ -f a || ls ]] && rtk ls; done"),
            ),
            (
                "if (true) then [[ -f a || ls ]] && git status; fi",
                Some("if (true) then [[ -f a || ls ]] && rtk git status; fi"),
            ),
            (
                "while (( 0 )) do [[ -f a || ls ]]; done; git status",
                Some("while (( 0 )) do [[ -f a || ls ]]; done; rtk git status"),
            ),
            (
                "case x in a) (ls) esac; [[ -f a || ls ]] || git status",
                Some("case x in a) (rtk ls) esac; [[ -f a || ls ]] || rtk git status"),
            ),
        ]);
    }

    /// A `case` pattern is never a command: after `in` and after each `;;`,
    /// `;&` or `;;&`, the words up to the pattern's `)` are patterns, and only
    /// an `esac` there or in command position closes the `case`.
    #[test]
    fn test_rewrite_never_reads_a_case_pattern_as_a_command() {
        assert_rewrites(&[
            (
                "case $x in a) echo hi ;; ls) ls ;; esac",
                Some("case $x in a) echo hi ;; ls) rtk ls ;; esac"),
            ),
            (
                "case $x in a) echo esac ;; (ls) ls ;; esac",
                Some("case $x in a) echo esac ;; (ls) rtk ls ;; esac"),
            ),
            (
                "case $x in a) ls;;& ls) ls;& (ls) ls;; esac",
                Some("case $x in a) rtk ls;;& ls) rtk ls;& (ls) rtk ls;; esac"),
            ),
            (
                "case $x in ls) echo esac; ls;; git) git status;; esac",
                Some("case $x in ls) echo esac; rtk ls;; git) rtk git status;; esac"),
            ),
            // An `esac` in command position ends the last arm.
            (
                "case $x in a) echo hi; esac; ls",
                Some("case $x in a) echo hi; esac; rtk ls"),
            ),
            (
                "case $x in a) case $y in ls) ls;; esac;; ls) ls;; esac; ls",
                Some("case $x in a) case $y in ls) rtk ls;; esac;; ls) rtk ls;; esac; rtk ls"),
            ),
            (
                "case $x in a) [[ -f a || ls ]] || ls;; esac",
                Some("case $x in a) [[ -f a || ls ]] || rtk ls;; esac"),
            ),
            (
                "(case $x in ls) ls;; esac) && git status",
                Some("(case $x in ls) rtk ls;; esac) && rtk git status"),
            ),
            (
                "case in in in) ls;; esac",
                Some("case in in in) rtk ls;; esac"),
            ),
            // Glued to more text, `esac` is a pattern word.
            (
                "case $x in a) ls;; esac*) ls;; esac",
                Some("case $x in a) rtk ls;; esac*) rtk ls;; esac"),
            ),
            ("case $x in esac; ls", Some("case $x in esac; rtk ls")),
            // A pattern with no `)` runs to the end of the line.
            ("case $x in a) echo;; ls; git status", None),
        ]);
    }

    #[test]
    fn test_case_terminators_lex_as_one_operator() {
        for (input, expected) in [(";;", ";;"), (";&", ";&"), (";;&", ";;&"), (";", ";")] {
            let tokens = tokenize(input);
            assert_eq!(tokens.len(), 1, "{input} should lex as one token");
            assert_eq!(tokens[0].kind, TokenKind::Operator);
            assert_eq!(tokens[0].value, expected);
            assert_eq!(tokens[0].offset, 0);
        }

        // No gap before `esac` does not glue it into the operator: bash reads
        // `;;esac` as two words, and so must the lexer, or the terminator
        // swallows the keyword that closes the statement.
        let tokens = tokenize(";;esac");
        assert_eq!(tokens.len(), 2, ";;esac should lex as two tokens");
        assert_eq!(
            (tokens[0].kind, tokens[0].value),
            (TokenKind::Operator, ";;")
        );
        assert_eq!((tokens[1].kind, tokens[1].value), (TokenKind::Arg, "esac"));
        assert_eq!(tokens[1].offset, 2);

        // A separator followed by a real background operator is still two
        // tokens, since the `&` is not glued to the `;`.
        let tokens = tokenize("a ; & b");
        assert_eq!(
            tokens
                .iter()
                .filter(|t| matches!(t.kind, TokenKind::Operator | TokenKind::Shellism))
                .count(),
            2
        );
    }

    #[test]
    fn test_subcommand_rules_require_token_boundaries() {
        // The pnpm case is covered separately. The sbt rule is included here
        // because it is already boundary-safe and guards the full issue family
        // against future regressions.
        let false_positives = [
            "git branchless status",
            "gh prs",
            "glab mrs",
            "cargo builder",
            "prettierish",
            "next builder",
            "playwrighting",
            "prismax",
            "docker psql",
            "kubectl getall",
            "oc status-check",
            "ruff checker",
            "sqlfluff linting",
            "pip installer",
            "uv pip installer",
            "go vetting",
            "sbt tester",
            "rake tester",
            "rails tester",
            "pio runner",
            "quarto renderer",
            "shopify themepark",
            "terraform planner",
            "trunk builder",
        ];

        for command in false_positives {
            assert!(
                matches!(
                    classify_command(command),
                    Classification::Unsupported { .. }
                ),
                "{command} must not classify as a supported command"
            );
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]),
                None,
                "{command} must not be rewritten"
            );
        }

        let valid_commands = [
            ("git branch status", "rtk git"),
            ("gh pr list", "rtk gh"),
            ("glab mr list", "rtk glab"),
            ("cargo build --release", "rtk cargo"),
            ("prettier --check .", "rtk prettier"),
            ("next build --turbo", "rtk next"),
            ("playwright test", "rtk playwright"),
            ("prisma migrate status", "rtk prisma"),
            ("docker ps", "rtk docker"),
            ("kubectl get pods", "rtk kubectl"),
            ("oc status", "rtk oc"),
            ("ruff check .", "rtk ruff"),
            ("sqlfluff lint .", "rtk sqlfluff"),
            ("pip install flask", "rtk pip"),
            ("uv pip install flask", "rtk uv"),
            ("go test ./...", "rtk go"),
            ("sbt test", "rtk sbt"),
            ("rake test", "rtk rake"),
            ("rake test:unit", "rtk rake"),
            ("rails test:system", "rtk rake"),
            ("bundle exec rake test:models", "rtk rake"),
            ("bin/rails test:integration", "rtk rake"),
            ("pio run", "rtk pio"),
            ("quarto render docs", "rtk quarto"),
            ("shopify theme push", "rtk shopify"),
            ("terraform plan", "rtk terraform"),
            ("trunk build", "rtk trunk"),
        ];

        for (command, expected_rtk_command) in valid_commands {
            match classify_command(command) {
                Classification::Supported { rtk_equivalent, .. } => {
                    assert_eq!(rtk_equivalent, expected_rtk_command, "{command}");
                }
                classification => panic!("{command} classified as {classification:?}"),
            }
        }
    }

    /// Only `nix search` is filtered: build, shell and eval output (builder logs,
    /// inner commands, error locations) must reach the agent as nix printed it.
    #[test]
    fn test_rewrite_nix_search_only() {
        for command in [
            "nix --offline search nixpkgs jq",
            "nix -L search nixpkgs jq",
            "nix search nixpkgs jq",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]),
                Some(format!("rtk {command}")),
                "{command}"
            );
        }
        for command in [
            "nix build nixpkgs#hello",
            "nix eval --expr 1",
            "nix flake show",
            "nix searchx",
            "nix -- search nixpkgs jq",
            "nix shell nixpkgs#cargo -c cargo build",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]),
                None,
                "{command} must not be rewritten"
            );
        }
    }

    #[test]
    fn test_rewrite_playwright() {
        let commands = vec![
            "npm exec playwright",
            "npm rum playwright",
            "npm run playwright",
            "npm run-script playwright",
            "npm urn playwright",
            "npm x playwright",
            "pnpm dlx playwright",
            "pnpm exec playwright",
            "pnpm run playwright",
            "pnpm run-script playwright",
            "npm playwright",
            "npx playwright",
            "pnpm playwright",
            "pnpx playwright",
            "playwright",
        ];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(&format!("{command} test"), &[]),
                Some("rtk playwright test".into()),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_next_build() {
        let commands = vec![
            "npm exec next build",
            "npm rum next build",
            "npm run next build",
            "npm run-script next build",
            "npm urn next build",
            "npm x next build",
            "pnpm dlx next build",
            "pnpm exec next build",
            "pnpm run next build",
            "pnpm run-script next build",
            "npm next build",
            "npx next build",
            "pnpm next build",
            "pnpx next build",
            "next build",
        ];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(&format!("{command} --turbo"), &[]),
                Some("rtk next --turbo".into()),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_pipe_final_safe_stage_only() {
        assert_eq!(
            rewrite_command_no_prefixes("git log -10 | grep feat", &[]),
            Some("git log -10 | rtk grep feat".into())
        );
    }

    #[test]
    fn test_rewrite_find_pipe_skipped() {
        // find in a pipe should NOT be rewritten — rtk find output format
        // is incompatible with pipe consumers like xargs (#439)
        assert_eq!(
            rewrite_command_no_prefixes("find . -name '*.rs' | xargs grep 'fn run'", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_find_pipe_wc_stays_raw() {
        assert_eq!(
            rewrite_command_no_prefixes("find src -type f | wc -l", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_multi_pipe_with_wc_final_stays_raw() {
        assert_eq!(
            rewrite_command_no_prefixes("git log | grep feat | wc -l", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_pipe_unsafe_final_stage_stays_raw() {
        assert_eq!(
            rewrite_command_no_prefixes("find . | xargs grep TODO", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes(
                "printf 'src/main.rs\\n' | grep -f /dev/null src/main.rs",
                &[]
            ),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes(
                "printf 'src/main.rs\\n' | rg --file=/dev/null src/main.rs",
                &[]
            ),
            None
        );
    }

    #[test]
    fn test_rewrite_malformed_pipeline_stays_raw() {
        assert_eq!(rewrite_command_no_prefixes("| grep FAILED", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("cargo test |", &[]), None);
        assert_eq!(
            rewrite_command_no_prefixes("cargo test | | grep FAILED", &[]),
            None
        );
    }

    // --- Safe pipe consumers: producer rewrite ---

    #[test]
    fn test_rewrite_pipe_safe_consumers_producer_rewritten() {
        assert_eq!(
            rewrite_command_no_prefixes("git log | tail -5", &[]),
            Some("rtk git log | tail -5".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("cargo test | tail -50", &[]),
            Some("rtk cargo test | tail -50".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("git diff | cat", &[]),
            Some("rtk git diff | cat".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("RUST_BACKTRACE=1 cargo test 2>&1 | tail -50", &[]),
            Some("RUST_BACKTRACE=1 rtk cargo test 2>&1 | tail -50".into())
        );
    }

    #[test]
    fn test_rewrite_git_ls_tree_folds_only_where_nothing_reads_its_lines() {
        for (cmd, expected) in [
            (
                "git ls-tree -r --name-only HEAD",
                Some("rtk git ls-tree -r --name-only HEAD"),
            ),
            (
                "git ls-tree HEAD | head -3",
                Some("rtk git ls-tree HEAD | head -3"),
            ),
            (
                "git ls-tree -r -z --name-only HEAD | cat",
                Some("rtk git ls-tree -r -z --name-only HEAD | cat"),
            ),
            ("git ls-tree -r --name-only HEAD | head -5", None),
            ("git ls-tree -r --name-only HEAD | cat", None),
            ("git ls-tree --name-status HEAD | tail -2", None),
            ("git -C src ls-tree -r --name-only HEAD | head -5", None),
            ("yadm -C src ls-tree -r --name-only HEAD | head -5", None),
            (
                "yadm -c core.quotePath=false ls-tree -r --name-only HEAD | cat",
                None,
            ),
            (
                "git  -C src ls-tree -r -z --name-only HEAD | head -5",
                Some("rtk git -C src ls-tree -r -z --name-only HEAD | head -5"),
            ),
            ("git  -C src ls-tree -r --name-only HEAD | head -5", None),
            (
                "git  -c core.quotePath=false ls-tree -r --name-only HEAD | cat",
                None,
            ),
            (
                "git show --name-only HEAD | head -5",
                Some("rtk git show --name-only HEAD | head -5"),
            ),
            (
                "git diff --name-status HEAD~3 | cat",
                Some("rtk git diff --name-status HEAD~3 | cat"),
            ),
            ("git\tls-tree -r --name-only HEAD | cat", None),
            (
                "git ls-tree -r --name-only HEAD | while read f; do echo \"$f\"; done",
                None,
            ),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]).as_deref(),
                expected,
                "{cmd}"
            );
        }
    }

    #[test]
    fn test_rewrite_git_ls_tree_globals_preserve_pipeline_lines() {
        for globals in [
            "-c core.quotePath=false",
            "-C src",
            "--git-dir=.git",
            "--git-dir .git",
            "--work-tree=.",
            "--work-tree .",
            "--no-pager",
            "--no-optional-locks",
            "--bare",
            "--literal-pathspecs",
            "--no-pager -c core.quotePath=false",
        ] {
            for format in ["--name-only", "--name-status"] {
                let cmd = format!("git {globals} ls-tree -r {format} HEAD");
                assert_eq!(
                    rewrite_command_no_prefixes(&cmd, &[]),
                    Some(format!("rtk {cmd}")),
                    "{cmd}"
                );
                for consumer in ["head -5", "tail -2", "cat"] {
                    let piped = format!("{cmd} | {consumer}");
                    assert_eq!(rewrite_command_no_prefixes(&piped, &[]), None, "{piped}");
                    let raw = format!("git {globals} ls-tree -r -z {format} HEAD | {consumer}");
                    assert_eq!(
                        rewrite_command_no_prefixes(&raw, &[]),
                        Some(format!("rtk {raw}")),
                        "{raw}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_git_ls_tree_declares_measured_savings() {
        let (status, savings) = status_and_savings("git ls-tree -r --name-only HEAD");
        assert_eq!(status, RtkStatus::Existing);
        assert_eq!(savings, 37.0);
    }

    #[test]
    fn test_rewrite_multi_pipe_all_safe_consumers() {
        assert_eq!(
            rewrite_command_no_prefixes("git log | head -20 | tail -5", &[]),
            Some("rtk git log | head -20 | tail -5".into())
        );
    }

    #[test]
    fn test_rewrite_pipe_safe_consumer_with_next_clause() {
        assert_eq!(
            rewrite_command_no_prefixes("git log | tail -5 && git status", &[]),
            Some("rtk git log | tail -5 && rtk git status".into())
        );
    }

    #[test]
    fn test_rewrite_pipe_mixed_consumers_stay_raw() {
        assert_eq!(
            rewrite_command_no_prefixes("git log | head | wc -l", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("git log | tail | xargs echo", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("git log | grep feat | wc -l", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_pipe_producer_no_rule_or_excluded_stays_raw() {
        assert_eq!(
            rewrite_command_no_prefixes("unknowncmd | tail -5", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("git log | tail -5", &["git log".into()]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("rtk git log | tail -5", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_pipe_consumer_decorations_stay_raw() {
        assert_eq!(
            rewrite_command_no_prefixes("git log | FOO=1 tail -5", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("git log | /usr/bin/tail -5", &[]),
            None
        );
        assert_eq!(rewrite_command_no_prefixes("git log |& tail -5", &[]), None);
    }

    #[test]
    fn test_rewrite_pipe_consumer_fd_dup_redirect_rewritten() {
        assert_eq!(
            rewrite_command_no_prefixes("git log | tail -5 2>&1", &[]),
            Some("rtk git log | tail -5 2>&1".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("git log | tail -5 2>/dev/null", &[]),
            Some("rtk git log | tail -5 2>/dev/null".into())
        );
    }

    #[test]
    fn test_rewrite_pipe_consumer_redirect_stays_raw() {
        assert_eq!(
            rewrite_command_no_prefixes("git log | tail -5 > out.txt", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("git log | cat > file.txt", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_pipe_read_producer_stays_raw() {
        assert_eq!(
            rewrite_command_no_prefixes("head -20 file.txt | tail -5", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("cat file.txt | tail -5", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("tail -20 file.txt | head -5", &[]),
            None
        );
    }

    fn assert_consumer_flag_blocks_rewrite(consumer: &str, spelling: &str) {
        let cmd = format!("git log | {consumer} {spelling}");
        assert_eq!(rewrite_command_no_prefixes(&cmd, &[]), None, "{cmd}");
    }

    /// Every shell spelling of a consumer's unsafe flag must keep the producer raw.
    /// Driven off `SAFE_PIPE_CONSUMERS` so a consumer added later is covered on arrival:
    /// `getopt_long` accepts any unambiguous prefix of a long option, and the shell strips
    /// quotes and backslashes before the flag ever reaches the consumer.
    #[test]
    fn test_unsafe_consumer_flag_spellings_stay_raw() {
        for consumer in SAFE_PIPE_CONSUMERS {
            for flag in consumer.unsafe_flags {
                let name = flag
                    .strip_prefix("--")
                    .expect("unsafe_flags entries are long options");
                for len in 1..=name.len() {
                    let abbrev = &name[..len];
                    for spelling in [
                        format!("--{abbrev}"),
                        format!("\"--{abbrev}\""),
                        format!("'--{abbrev}'"),
                        format!("\\-\\-{abbrev}"),
                        format!("--{abbrev}=x"),
                    ] {
                        assert_consumer_flag_blocks_rewrite(consumer.name, &spelling);
                    }
                }
            }

            for ch in consumer.unsafe_flag_chars {
                for spelling in [
                    format!("-{ch}"),
                    format!("\"-{ch}\""),
                    format!("'-{ch}'"),
                    format!("\\-{ch}"),
                    format!("-{ch}q"),
                    format!("-q{ch}"),
                    format!("-{ch}n20"),
                ] {
                    assert_consumer_flag_blocks_rewrite(consumer.name, &spelling);
                }
            }
        }
    }

    /// Guards the test above against passing vacuously if the consumer table empties.
    #[test]
    fn test_safe_consumer_spellings_still_rewrite() {
        for cmd in [
            "git log | cat",
            "git log | head -20",
            "git log | tail -20",
            "git log | tail -n 20",
        ] {
            assert!(
                rewrite_command_no_prefixes(cmd, &[]).is_some(),
                "{cmd} should rewrite"
            );
        }
    }

    #[test]
    fn test_rewrite_pipe_following_tail_stays_raw() {
        for cmd in [
            "git log | tail -f",
            "git log | tail -F",
            "git log | tail --follow",
            "git log | tail --follow=name",
            "git log | tail --foll",
            "git log | tail --f",
            "git log | tail -fn20",
            "git log | tail \"-f\"",
            "git log | tail \\-f",
        ] {
            assert_eq!(rewrite_command_no_prefixes(cmd, &[]), None, "{cmd}");
        }
        assert_eq!(
            rewrite_command_no_prefixes("git log | tail -n 20", &[]),
            Some("rtk git log | tail -n 20".into())
        );
    }

    #[test]
    fn test_rewrite_pipe_producer_unsafe_rules_stay_raw() {
        assert_eq!(
            rewrite_command_no_prefixes("ping 127.0.0.1 | head -5", &[]),
            None
        );
        assert_eq!(rewrite_command_no_prefixes("vitest | head", &[]), None);
        assert_eq!(
            rewrite_command_no_prefixes("npm run dev | head -5", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("docker logs app | tail -20", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_pipe_producer_pattern_file_stays_raw() {
        assert_eq!(
            rewrite_command_no_prefixes("grep -f patterns.txt input.txt | cat", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("rg --file=patterns.txt input.txt | cat", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("grep foo src/main.rs | head -5", &[]),
            Some("rtk grep foo src/main.rs | head -5".into())
        );
    }

    #[test]
    fn test_rewrite_pipe_producer_file_list_stays_raw() {
        // A folded list keeps its prefix in the first line, which `tail` drops.
        for cmd in [
            "grep -rl foo src | tail -3",
            "grep -rL foo . | head -5",
            "rg -l foo | tail",
            "rg --files src | cat",
        ] {
            assert_eq!(rewrite_command_no_prefixes(cmd, &[]), None, "{cmd}");
        }
        // `-c` with `-l` is not folded, and `-e -l` makes `-l` the pattern.
        assert_eq!(
            rewrite_command_no_prefixes("grep -rlc foo src | tail -3", &[]),
            Some("rtk grep -rlc foo src | tail -3".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("grep -e -l src | tail -3", &[]),
            Some("rtk grep -e -l src | tail -3".into())
        );
    }

    #[test]
    fn test_rewrite_pipe_producer_batch_rules_rewritten() {
        assert_eq!(
            rewrite_command_no_prefixes("pytest | tail -20", &[]),
            Some("rtk pytest | tail -20".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("terraform plan | head -40", &[]),
            Some("rtk terraform plan | head -40".into())
        );
    }

    #[test]
    fn test_rewrite_pipe_final_grep_beats_producer_path() {
        assert_eq!(
            rewrite_command_no_prefixes("git log | grep feat", &[]),
            Some("git log | rtk grep feat".into())
        );
    }

    #[test]
    fn test_rewrite_find_no_pipe_still_rewritten() {
        // find WITHOUT a pipe should still be rewritten
        assert_eq!(
            rewrite_command_no_prefixes("find . -name '*.rs'", &[]),
            Some("rtk find . -name '*.rs'".into())
        );
    }

    #[test]
    fn test_rewrite_heredoc_returns_none() {
        assert_eq!(
            rewrite_command_no_prefixes("cat <<'EOF'\nfoo\nEOF", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_empty_returns_none() {
        assert_eq!(rewrite_command_no_prefixes("", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("   ", &[]), None);
    }

    #[test]
    fn test_rewrite_mixed_compound_partial() {
        // First segment already RTK, second gets rewritten
        assert_eq!(
            rewrite_command_no_prefixes("rtk git add . && cargo test", &[]),
            Some("rtk git add . && rtk cargo test".into())
        );
    }

    // --- #345: RTK_DISABLED ---

    #[test]
    fn test_rewrite_rtk_disabled_curl() {
        assert_eq!(
            rewrite_command_no_prefixes("RTK_DISABLED=1 curl https://example.com", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_rtk_disabled_git_status() {
        assert_eq!(
            rewrite_command_no_prefixes("RTK_DISABLED=1 git status", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_rtk_disabled_multi_env() {
        assert_eq!(
            rewrite_command_no_prefixes("FOO=1 RTK_DISABLED=1 git status", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_rtk_disabled_warns_on_stderr() {
        assert_eq!(
            rewrite_command_no_prefixes("RTK_DISABLED=1 git status", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_rtk_disabled_subprocess_warns() {
        if !test_isolation::rtk_binary_is_built() {
            return;
        }

        let output = test_isolation::rtk_command()
            .args(["rewrite", "RTK_DISABLED=1 git status"])
            .output()
            .expect("Failed to run rtk");

        assert!(
            !output.status.success(),
            "Should exit non-zero (no rewrite)"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("RTK_DISABLED=1 detected"),
            "Should warn on stderr, got: {}",
            stderr
        );
    }

    /// The appending spelling disables like the plain one: the command is left alone.
    #[test]
    fn test_rewrite_rtk_disabled_append_assignment_skips() {
        assert_eq!(
            rewrite_command_no_prefixes("RTK_DISABLED+=1 git status", &[]),
            None
        );
    }

    /// An assignment that is a statement of its own, with nothing after it to skip, only sets a
    /// shell variable: the command behind the `;` or `&&` is rewritten as usual. So is a command
    /// behind a quoted value that only mentions the variable.
    #[test]
    fn test_rewrite_rtk_disabled_statement_is_not_a_prefix() {
        for (cmd, rewritten) in [
            (
                "FOO=1 RTK_DISABLED=1; git status",
                "FOO=1 RTK_DISABLED=1; rtk git status",
            ),
            (
                "MSG='use RTK_DISABLED=1' git status",
                "MSG='use RTK_DISABLED=1' rtk git status",
            ),
            (
                "MSG='use RTK_DISABLED=1'; git status",
                "MSG='use RTK_DISABLED=1'; rtk git status",
            ),
            (
                "RTK_DISABLED=1 && git status",
                "RTK_DISABLED=1 && rtk git status",
            ),
            (
                "RTK_DISABLED=1; git status",
                "RTK_DISABLED=1; rtk git status",
            ),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                Some(rewritten.into()),
                "{cmd}"
            );
        }
        assert_eq!(rewrite_command_no_prefixes("RTK_DISABLED=1", &[]), None);
    }

    /// `rtk rewrite` warns an agent that a command was skipped, so it stays silent when no
    /// command followed the assignment, and when the variable is only mentioned in a quoted value
    /// (a commit message). What it prints is pinned in process, by the rewrite tests.
    #[test]
    fn test_rewrite_rtk_disabled_statement_does_not_warn() {
        if !test_isolation::rtk_binary_is_built() {
            return;
        }

        for cmd in [
            "FOO=1 RTK_DISABLED=1; git status",
            "MSG='use RTK_DISABLED=1' git status",
            "MSG='use RTK_DISABLED=1'; git status",
            "RTK_DISABLED=1",
            "RTK_DISABLED=1 && git status",
            "RTK_DISABLED=1; git status",
        ] {
            let output = test_isolation::rtk_command()
                .args(["rewrite", cmd])
                .output()
                .expect("Failed to run rtk");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !stderr.contains("RTK_DISABLED=1 detected"),
                "no warning for {cmd:?}, got: {stderr}"
            );
        }
    }

    #[test]
    fn test_rewrite_non_rtk_disabled_env_still_rewrites() {
        assert_eq!(
            rewrite_command_no_prefixes("SOME_VAR=1 git status", &[]),
            Some("SOME_VAR=1 rtk git status".into())
        );
    }

    #[test]
    fn test_rewrite_env_quoted_value_with_spaces() {
        assert_eq!(
            rewrite_command_no_prefixes(
                r#"GIT_SSH_COMMAND="ssh -o StrictHostKeyChecking=no" git push"#,
                &[]
            ),
            Some(r#"GIT_SSH_COMMAND="ssh -o StrictHostKeyChecking=no" rtk git push"#.into())
        );
    }

    #[test]
    fn test_rewrite_env_single_quoted_value_with_spaces() {
        assert_eq!(
            rewrite_command_no_prefixes("EDITOR='vim -u NONE' git commit", &[]),
            Some("EDITOR='vim -u NONE' rtk git commit".into())
        );
    }

    #[test]
    fn test_rewrite_env_quoted_plus_unquoted() {
        assert_eq!(
            rewrite_command_no_prefixes(r#"FOO="bar baz" BAR=1 git status"#, &[]),
            Some(r#"FOO="bar baz" BAR=1 rtk git status"#.into())
        );
    }

    #[test]
    fn test_rewrite_env_concatenated_quoted_and_unquoted_value() {
        assert_eq!(
            rewrite_command_no_prefixes("FOO='bar baz'qux git status", &[]),
            Some("FOO='bar baz'qux rtk git status".into())
        );
    }

    #[test]
    fn test_rewrite_env_escaped_quotes_in_value() {
        assert_eq!(
            rewrite_command_no_prefixes(r#"FOO="he said \"hello\"" git status"#, &[]),
            Some(r#"FOO="he said \"hello\"" rtk git status"#.into())
        );
    }

    #[test]
    fn test_classify_env_quoted_value_stripped() {
        assert_eq!(
            classify_command(r#"GIT_SSH_COMMAND="ssh -o StrictHostKeyChecking=no" git push"#),
            Classification::Supported {
                rule: rule_of("rtk git"),
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    // --- #346: 2>&1 and &> redirect detection ---

    #[test]
    fn test_rewrite_redirect_2_gt_amp_1_with_pipe() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test 2>&1 | grep FAILED", &[]),
            Some("cargo test 2>&1 | rtk grep FAILED".into())
        );
    }

    #[test]
    fn test_rewrite_redirect_2_gt_amp_1_trailing() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test 2>&1", &[]),
            Some("rtk cargo test 2>&1".into())
        );
    }

    #[test]
    fn test_rewrite_redirect_plain_2_devnull() {
        // 2>/dev/null has no `&`, never broken — non-regression
        assert_eq!(
            rewrite_command_no_prefixes("git status 2>/dev/null", &[]),
            Some("rtk git status 2>/dev/null".into())
        );
    }

    #[test]
    fn test_rewrite_redirect_2_gt_amp_1_with_and() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test 2>&1 && echo done", &[]),
            Some("rtk cargo test 2>&1 && echo done".into())
        );
    }

    #[test]
    fn test_rewrite_redirect_amp_gt_devnull() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test &>/dev/null", &[]),
            Some("rtk cargo test &>/dev/null".into())
        );
    }

    #[test]
    fn test_rewrite_redirect_double() {
        // Double redirect: only last one stripped, but full command rewrites correctly
        assert_eq!(
            rewrite_command_no_prefixes("git status 2>&1 >/dev/null", &[]),
            Some("rtk git status 2>&1 >/dev/null".into())
        );
    }

    #[test]
    fn test_rewrite_redirect_fd_close() {
        // 2>&- (close stderr fd)
        assert_eq!(
            rewrite_command_no_prefixes("git status 2>&-", &[]),
            Some("rtk git status 2>&-".into())
        );
    }

    #[test]
    fn test_rewrite_redirect_quotes_not_stripped() {
        // Redirect-like chars inside quotes should NOT be stripped
        // Known limitation: apostrophes cause conservative no-strip (safe fallback)
        let result = rewrite_command_no_prefixes("git commit -m \"it's fixed\" 2>&1", &[]);
        assert!(
            result.is_some(),
            "Should still rewrite even with apostrophe"
        );
    }

    #[test]
    fn test_rewrite_background_amp_non_regression() {
        // background `&` must still work after redirect fix
        assert_eq!(
            rewrite_command_no_prefixes("cargo test & git status", &[]),
            Some("rtk cargo test & rtk git status".into())
        );
    }

    // --- P0.2: head -N rewrite ---

    #[test]
    fn test_head_tail_honour_exclude_commands() {
        // head/tail rewrite to `rtk read`; excluding them must suppress that.
        let excluded = vec!["head".to_string(), "tail".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("head -20 src/main.rs", &excluded),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("tail -20 src/main.rs", &excluded),
            None
        );
        // An env prefix is a layer the walk peels before `decide` reaches this
        // branch, so the exclusion still applies to the wrapped head/tail.
        assert_eq!(
            rewrite_command_no_prefixes("RUST_LOG=debug tail -20 src/main.rs", &excluded),
            None
        );
        // ...and must not affect unrelated commands.
        assert_eq!(
            rewrite_command_no_prefixes("git status", &excluded),
            Some("rtk git status".into())
        );
    }

    #[test]
    fn test_routable_wrapper_honours_exclude_commands() {
        // `uv run` is a routable wrapper: when the inner rewrite is dropped it
        // falls through and re-tests `uv run <cmd>` as a `uv` invocation. That
        // fall-through must not resurrect a command the user excluded.
        let excluded = vec!["head".to_string(), "tail".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("uv run head -20 src/main.rs", &excluded),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("uv run cat src/main.rs", &["cat".to_string()]),
            None
        );
        // A non-excluded inner command still rewrites through the wrapper.
        assert_eq!(
            rewrite_command_no_prefixes("uv run head -20 src/main.rs", &["cat".to_string()]),
            Some("uv run rtk read src/main.rs --head-lines 20".into())
        );
    }

    #[test]
    fn test_routable_wrapper_honours_opt_outs_inside_shell_script() {
        // #4704: a quoted script that holds an excluded command or an
        // `RTK_DISABLED=` prefix must not be routed whole through `rtk uv run`.
        let excluded = vec!["pytest".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes(
                "uv run bash -c 'git status \\\n -s'",
                &["^git status -s".to_string()]
            ),
            None,
            "read as the shell joins it"
        );
        assert_eq!(
            rewrite_command_no_prefixes("uv run bash -c 'a[1 # 2]=b; git status'", &[]),
            None,
            "a script it cannot join"
        );
        assert_eq!(
            rewrite_command_no_prefixes("uv run bash -c 'pytest'", &excluded),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("uv run bash -c 'timeout 5 pytest -q'", &excluded),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("uv run bash -c 'RTK_DISABLED=1 git status'", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("uv run sh -c \"FOO=1 RTK_DISABLED=1 git status\"", &[]),
            None
        );
        // The exclusion is matched past an env prefix.
        assert_eq!(
            rewrite_command_no_prefixes("uv run bash -c 'FOO=1 pytest'", &excluded),
            None
        );
        // A script behind a process wrapper is read too.
        assert_eq!(
            rewrite_command_no_prefixes("uv run timeout 5 bash -c 'pytest'", &excluded),
            None
        );
        // Every segment of the script is read, not only the first, and past a
        // pipe in an earlier segment.
        assert_eq!(
            rewrite_command_no_prefixes("uv run bash -c 'echo hi; pytest'", &excluded),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("uv run bash -c 'echo hi | head -1; pytest'", &excluded),
            None
        );
        // The script's other commands are still rewritten in place.
        assert_eq!(
            rewrite_command_no_prefixes("uv run bash -c 'pytest && git status'", &excluded),
            Some("uv run bash -c 'pytest && rtk git status'".into())
        );
        // A nested quoted shell is inspected too.
        assert_eq!(
            rewrite_command_no_prefixes("uv run bash -c 'bash -c \"pytest\"'", &excluded),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes(
                "uv run bash -c 'bash -c \"RTK_DISABLED=1 git status\"'",
                &[]
            ),
            None
        );
        // A script with nothing opted out keeps the existing fall-through.
        assert_eq!(
            rewrite_command_no_prefixes("uv run bash -c 'pytest'", &[]),
            Some("uv run bash -c 'rtk pytest'".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("uv run bash -c 'python script.py'", &excluded),
            Some("rtk uv run bash -c 'python script.py'".into())
        );
    }

    #[test]
    fn test_head_tail_rewrite_when_not_excluded() {
        assert_eq!(
            rewrite_command_no_prefixes("head -20 src/main.rs", &["cat".to_string()]),
            Some("rtk read src/main.rs --head-lines 20".into())
        );
    }

    #[test]
    fn test_rewrite_head_numeric_flag() {
        // head -20 file → rtk read file --head-lines 20 (not rtk read -20 file)
        assert_eq!(
            rewrite_command_no_prefixes("head -20 src/main.rs", &[]),
            Some("rtk read src/main.rs --head-lines 20".into())
        );
    }

    /// A single token that the shell expands into several operands must stay
    /// native: `rtk read` concatenates files, losing `head`'s `==> name <==`
    /// banners. Covers the newly added `-n N` / `--lines N` routes, which had
    /// no matcher at all before and so were native by accident.
    #[test]
    fn test_rewrite_head_expanding_operand_stays_native() {
        for cmd in [
            "head src/core/*.rs",
            "head -1 src/core/*.rs",
            "head -n 1 src/core/*.rs",
            "head --lines 1 src/core/*.rs",
            "head --lines=1 src/core/*.rs",
            "head -n 1 src/core/{a,b}.rs",
            "head -n 1 $FILES",
            "head -n 1 src/core/?.rs",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                None,
                "expanding operand must stay native: {}",
                cmd
            );
        }
    }

    /// `head -n 1 --help` must reach `head`, not print `rtk read`'s help. The
    /// quoted and escaped spellings matter as much as the bare one: the matcher
    /// sees shell source, so `'--'` and `\--help` slip past a leading-`-` test
    /// while still reaching the tool as options.
    #[test]
    fn test_rewrite_head_option_operand_stays_native() {
        for cmd in [
            "head -n 1 --help",
            "head --lines 1 --version",
            "head --help",
            "head -n 1 '--'",
            "head -n 1 \"--\"",
            "head -n 1 '--help'",
            "head -n 1 \"--help\"",
            "head -n 1 \\--help",
            "head '--'",
            "head -n 1 #comment",
            "head #comment",
            "head -n 1 a|b",
            "head -n 1 (x)",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                None,
                "option-like operand must stay native: {}",
                cmd
            );
        }
    }

    /// The same expansion hazard applied to `tail`, which shared the code path.
    #[test]
    fn test_rewrite_tail_expanding_operand_stays_native() {
        for cmd in [
            "tail -20 src/core/*.rs",
            "tail -n 20 src/core/*.rs",
            "tail --lines 20 $FILES",
            "tail -n 1 '--'",
            "tail -n 1 \\--help",
            "tail -n 1 #comment",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                None,
                "expanding operand must stay native: {}",
                cmd
            );
        }
    }

    /// `;` and `&` are operators the lexer splits on before the operand is ever
    /// examined, so the trailing text is a separate command and the real operand
    /// is just `f`. These rewrite, and should: the allowlist only has to judge
    /// characters that survive segmentation.
    #[test]
    fn test_rewrite_head_operand_after_operator_split() {
        assert_eq!(
            rewrite_command_no_prefixes("head -n 1 f;rm", &[]),
            Some("rtk read f --head-lines 1;rm".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("head -n 1 a&b", &[]),
            Some("rtk read a --head-lines 1&b".into())
        );
    }

    /// Bash's `$IFS` is space, tab and newline, and the rule patterns match
    /// `[ \t\n]+`, so a tab-separated command classifies as Supported. The rewrite
    /// then has to agree, or the hook reports coverage it does not deliver
    /// and the command streams raw (#4100).
    #[test]
    fn test_a_tab_separates_a_command_from_its_prefix() {
        for (cmd, expected) in [
            ("ls\t-la", "rtk ls -la"),
            // cargo's own spacing is kept as typed.
            ("cargo\tbuild", "rtk cargo\tbuild"),
            // Wrapper prefixes peel on a tab as they do on a space, and the
            // tab itself is the author's text.
            ("noglob\tls -la", "noglob\trtk ls -la"),
            ("command\tls -la", "command\trtk ls -la"),
            ("exec\tls -la", "exec\trtk ls -la"),
            ("uv run\tls -la", "uv run\trtk ls -la"),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]).as_deref(),
                Some(expected),
                "{cmd:?} classifies as Supported, so it has to rewrite"
            );
        }
    }

    /// The two sides have to agree about what a command is: anything
    /// `classify_command` calls Supported must produce a rewrite, or
    /// `rtk discover` counts coverage the hook never delivers.
    #[test]
    fn test_supported_classification_implies_a_rewrite() {
        const SEPARATORS: &[&str] = &[" ", "\t", "  ", " \t "];
        // Shapes a rule pattern matches directly, where "did it rewrite" is
        // the whole question. Wrappers are deliberately absent. `noglob` and
        // the other shell keywords because no rule names them, so
        // `classify_command` never calls them Supported; `uv run` because a
        // broken wrapper peel still returns `Some` — the wrong text, routed to
        // `rtk uv` instead of peeling — and presence alone cannot see that.
        // Both are pinned by the exact-output table above.
        const COMMANDS: &[&str] = &["ls|-la", "cargo|build", "git|status", "grep|-rn foo"];

        let mut silent: Vec<&str> = Vec::new();
        for shape in COMMANDS {
            let mut checked = 0;
            for separator in SEPARATORS {
                let cmd = shape.replace('|', separator);
                if !matches!(classify_command(&cmd), Classification::Supported { .. }) {
                    continue;
                }
                checked += 1;
                assert!(
                    rewrite_command_no_prefixes(&cmd, &[]).is_some(),
                    "{cmd:?} classifies as Supported but does not rewrite"
                );
            }
            // Per shape, not in total: a shape that never classifies Supported
            // contributes nothing, and a total is large enough to hide it.
            if checked < SEPARATORS.len() {
                silent.push(shape);
            }
        }
        assert!(
            silent.is_empty(),
            "these shapes do not classify as Supported for every separator, so \
             they assert nothing here: {silent:#?}"
        );
    }

    /// The rewrite replaces commands, so everything that is not a command must
    /// come through untouched. Removing each inserted `rtk ` has to give back
    /// the input exactly — no operator respaced, no newline collapsed, no
    /// separator invented.
    ///
    /// Stated as a property because what it catches is spacing, and nobody
    /// writes a case for the spacing they did not think of.
    #[test]
    fn test_rewrite_changes_commands_and_nothing_else() {
        const COMMANDS: &[&str] = &["ls", "ls -la", "cargo build", "echo hi", "nosuchtool x"];
        const GAPS: &[&str] = &["", " ", "  ", "\t"];
        const JOINERS: &[&str] = &[
            " && ", "&&", "  &&  ", " || ", "||", "; ", ";", "  ;  ", " & ", "&", " | ", "|",
            " ;; ", ";;", ";&", ";;&", "\n", " \n ", "\n\n", "\t&&\t",
        ];

        let mut corpus: Vec<String> = Vec::new();
        for left in COMMANDS {
            for joiner in JOINERS {
                for right in COMMANDS {
                    corpus.push(format!("{left}{joiner}{right}"));
                }
            }
        }
        // Derived from the tables the production code reads, not listed by
        // hand: a wrapper or consumer added later is covered without anyone
        // remembering to add it here. Every one of these rejoins text around
        // a command, and every one of them collapsed the gap at some point.
        let mut groups: Vec<(&str, Vec<String>)> = Vec::new();

        let mut wrapped = Vec::new();
        for family in families::ALL
            .iter()
            .filter(|f| !matches!(f.form, Form::RunWord))
        {
            let wrapper = family.head;
            // `timeout` takes a duration before the command it wraps.
            let operand = match family.form {
                Form::Wrapper(spec) => "5 ".repeat(spec.operands),
                _ => String::new(),
            };
            for gap in GAPS {
                wrapped.push(format!("{wrapper} {operand}{gap}ls -la"));
                wrapped.push(format!("{wrapper} {operand}{gap}ls -la && ls"));
            }
        }
        groups.push(("wrapper prefixes", wrapped));

        let mut piped = Vec::new();
        for consumer in SAFE_PIPE_CONSUMERS {
            for gap in GAPS {
                for pipe_gap in GAPS {
                    piped.push(format!("ls -la{gap}|{pipe_gap}{} -3", consumer.name));
                }
            }
        }
        groups.push(("safe pipe consumers", piped));

        // A `case` arm's terminator may sit flush against `esac`. The
        // terminator is one operator and `esac` the word after it, so the gap
        // between them — including no gap at all — is text the emitter has
        // to leave exactly as written, or `;;esac` comes back as `;; esac`.
        let mut cased = Vec::new();
        for terminator in [";;", ";&", ";;&"] {
            for gap in GAPS {
                cased.push(format!("case x in x) echo 1{terminator}{gap}esac; ls -la"));
                cased.push(format!("ls -la; case x in x) echo 1{terminator}{gap}esac"));
            }
        }
        groups.push(("case terminators against esac", cased));

        for (label, group) in &groups {
            let rewritten = group
                .iter()
                .filter(|c| rewrite_command_no_prefixes(c, &[]).is_some())
                .count();
            // A group that stops rewriting asserts nothing. That is how the
            // pipe cases sat here proving nothing while a real bug lived
            // behind them.
            assert!(
                rewritten * 2 >= group.len(),
                "{label}: only {rewritten} of {} inputs rewrite, so this group \
                 no longer exercises the emitter",
                group.len()
            );
            corpus.extend(group.iter().cloned());
        }

        for cmd in &corpus {
            let Some(out) = rewrite_command_no_prefixes(cmd, &[]) else {
                continue;
            };
            // The whole command is trimmed on the way in, which is separate
            // from what the emitter owns: the text between one command and
            // the next.
            let restored = out.replace("rtk ", "");
            assert_eq!(
                restored,
                cmd.trim().replace("rtk ", ""),
                "rewrite altered text outside a command\n  in:  {cmd:?}\n  out: {out:?}"
            );
        }
    }

    /// A trailing redirect is stripped before the operand is judged, so `a>b`
    /// rewrites with operand `a` — but the suffix must not fuse onto the numeric
    /// flag value, or the shell reads `1>b` as an fd-1 redirect and
    /// `--head-lines` loses its argument.
    #[test]
    fn test_rewrite_head_redirect_suffix_keeps_flag_value() {
        assert_eq!(
            rewrite_command_no_prefixes("head -n 1 a>b", &[]),
            Some("rtk read a --head-lines 1 >b".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("tail -n 1 a>b", &[]),
            Some("rtk read a --tail-lines 1 >b".into())
        );
        // An already-spaced suffix must not gain a second space.
        assert_eq!(
            rewrite_command_no_prefixes("head -n 1 a > b", &[]),
            Some("rtk read a --head-lines 1 > b".into())
        );
    }

    /// Shapes the allowlist must keep accepting, including a non-ASCII name.
    #[test]
    fn test_rewrite_head_accepts_ordinary_paths() {
        for (cmd, want) in [
            (
                "head -10 /tmp/seq.txt",
                "rtk read /tmp/seq.txt --head-lines 10",
            ),
            ("head ./a-b_c.txt", "rtk read ./a-b_c.txt --head-lines 10"),
            ("head ~/x.txt", "rtk read ~/x.txt --head-lines 10"),
            (
                "head /tmp/a.b.c-d_e.txt",
                "rtk read /tmp/a.b.c-d_e.txt --head-lines 10",
            ),
            (
                "head src/日本語.rs",
                "rtk read src/日本語.rs --head-lines 10",
            ),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                Some(want.into()),
                "must still rewrite: {}",
                cmd
            );
        }
    }

    #[test]
    fn test_rewrite_tail_plain_operand_still_rewrites() {
        assert_eq!(
            rewrite_command_no_prefixes("tail -20 src/main.rs", &[]),
            Some("rtk read src/main.rs --tail-lines 20".into())
        );
    }

    #[test]
    fn test_rewrite_head_n_space_flag() {
        assert_eq!(
            rewrite_command_no_prefixes("head -n 50 src/lib.rs", &[]),
            Some("rtk read src/lib.rs --head-lines 50".into())
        );
    }

    #[test]
    fn test_rewrite_head_lines_space_flag() {
        assert_eq!(
            rewrite_command_no_prefixes("head --lines 50 src/lib.rs", &[]),
            Some("rtk read src/lib.rs --head-lines 50".into())
        );
    }

    /// Multi-file and optioned bare forms stay native: the rewrite emits one
    /// path (see `is_single_file_operand`), and `head` prints `==> name <==`
    /// banners for several files, which a concatenated read cannot reproduce.
    #[test]
    fn test_rewrite_head_bare_multifile_stays_native() {
        assert_eq!(rewrite_command_no_prefixes("head a.txt b.txt", &[]), None);
    }

    #[test]
    fn test_rewrite_head_unsupported_option_stays_native() {
        assert_eq!(rewrite_command_no_prefixes("head -c 10 f.bin", &[]), None);
    }

    #[test]
    fn test_rewrite_head_lines_long_flag() {
        assert_eq!(
            rewrite_command_no_prefixes("head --lines=50 src/lib.rs", &[]),
            Some("rtk read src/lib.rs --head-lines 50".into())
        );
    }

    #[test]
    fn test_rewrite_head_no_flag_still_rewrites() {
        // plain `head file` means ten lines, so the rewrite must bound the read
        // rather than dumping the whole file.
        assert_eq!(
            rewrite_command_no_prefixes("head src/main.rs", &[]),
            Some("rtk read src/main.rs --head-lines 10".into())
        );
    }

    #[test]
    fn test_rewrite_head_other_flag_skipped() {
        // head -c 100 file: unsupported flag, skip rewriting
        assert_eq!(
            rewrite_command_no_prefixes("head -c 100 src/main.rs", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_tail_numeric_flag() {
        assert_eq!(
            rewrite_command_no_prefixes("tail -20 src/main.rs", &[]),
            Some("rtk read src/main.rs --tail-lines 20".into())
        );
    }

    #[test]
    fn test_rewrite_tail_n_space_flag() {
        assert_eq!(
            rewrite_command_no_prefixes("tail -n 12 src/lib.rs", &[]),
            Some("rtk read src/lib.rs --tail-lines 12".into())
        );
    }

    #[test]
    fn test_rewrite_tail_lines_long_flag() {
        assert_eq!(
            rewrite_command_no_prefixes("tail --lines=7 src/lib.rs", &[]),
            Some("rtk read src/lib.rs --tail-lines 7".into())
        );
    }

    #[test]
    fn test_rewrite_tail_lines_space_flag() {
        assert_eq!(
            rewrite_command_no_prefixes("tail --lines 7 src/lib.rs", &[]),
            Some("rtk read src/lib.rs --tail-lines 7".into())
        );
    }

    #[test]
    fn test_rewrite_tail_other_flag_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("tail -c 100 src/main.rs", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_tail_plain_file_skipped() {
        assert_eq!(rewrite_command_no_prefixes("tail src/main.rs", &[]), None);
    }

    // --- Issue #1362: head/tail with multiple files falls back to native command ---
    //
    // The head/tail rewrite emits a single positional path (see
    // `is_single_file_operand`), even though `rtk read` itself accepts several, in
    // a shape that maps cleanly to `head -N`. Rewriting `head -N a b c` to
    // `rtk read a b c --max-lines N` previously produced a command where `rtk read`
    // would concatenate the files without the `==> name <==` banners that native
    // `head` emits, so the fix is to skip the rewrite and let the shell run the
    // real `head`/`tail` binary.

    #[test]
    fn test_rewrite_head_numeric_flag_multi_file_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("head -3 /tmp/a /tmp/b /tmp/c", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_head_lines_long_flag_multi_file_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("head --lines=50 src/main.rs src/lib.rs", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_tail_numeric_flag_multi_file_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("tail -20 a.log b.log", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_tail_n_space_flag_multi_file_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("tail -n 12 a.log b.log c.log", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_tail_lines_eq_multi_file_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("tail --lines=7 a.log b.log", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_tail_lines_space_multi_file_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("tail --lines 7 a.log b.log", &[]),
            None
        );
    }

    // --- New registry entries ---

    #[test]
    fn test_classify_gh_release() {
        assert!(matches!(
            classify_command("gh release list"),
            Classification::Supported {
                rtk_equivalent: "rtk gh",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_glab_mr() {
        assert!(matches!(
            classify_command("glab mr list"),
            Classification::Supported {
                rtk_equivalent: "rtk glab",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_glab_ci() {
        assert!(matches!(
            classify_command("glab ci list"),
            Classification::Supported {
                rtk_equivalent: "rtk glab",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_glab_release() {
        assert!(matches!(
            classify_command("glab release list"),
            Classification::Supported {
                rtk_equivalent: "rtk glab",
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_glab_mr_list() {
        assert_eq!(
            rewrite_command_no_prefixes("glab mr list", &[]),
            Some("rtk glab mr list".into())
        );
    }

    #[test]
    fn test_rewrite_glab_ci_status() {
        assert_eq!(
            rewrite_command_no_prefixes("glab ci status", &[]),
            Some("rtk glab ci status".into())
        );
    }

    #[test]
    fn test_classify_cargo_install() {
        assert!(matches!(
            classify_command("cargo install rtk"),
            Classification::Supported {
                rtk_equivalent: "rtk cargo",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_docker_run() {
        assert!(matches!(
            classify_command("docker run --rm ubuntu bash"),
            Classification::Supported {
                rtk_equivalent: "rtk docker",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_docker_exec() {
        assert!(matches!(
            classify_command("docker exec -it mycontainer bash"),
            Classification::Supported {
                rtk_equivalent: "rtk docker",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_docker_build() {
        assert!(matches!(
            classify_command("docker build -t myimage ."),
            Classification::Supported {
                rtk_equivalent: "rtk docker",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_kubectl_describe() {
        assert!(matches!(
            classify_command("kubectl describe pod mypod"),
            Classification::Supported {
                rtk_equivalent: "rtk kubectl",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_kubectl_apply() {
        assert!(matches!(
            classify_command("kubectl apply -f deploy.yaml"),
            Classification::Supported {
                rtk_equivalent: "rtk kubectl",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_tree() {
        assert!(matches!(
            classify_command("tree src/"),
            Classification::Supported {
                rtk_equivalent: "rtk tree",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_diff() {
        assert!(matches!(
            classify_command("diff file1.txt file2.txt"),
            Classification::Supported {
                rtk_equivalent: "rtk diff",
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_tree() {
        assert_eq!(
            rewrite_command_no_prefixes("tree src/", &[]),
            Some("rtk tree src/".into())
        );
    }

    #[test]
    fn test_rewrite_diff() {
        assert_eq!(
            rewrite_command_no_prefixes("diff file1.txt file2.txt", &[]),
            Some("rtk diff file1.txt file2.txt".into())
        );
    }

    #[test]
    fn test_rewrite_gh_release() {
        assert_eq!(
            rewrite_command_no_prefixes("gh release list", &[]),
            Some("rtk gh release list".into())
        );
    }

    #[test]
    fn test_rewrite_cargo_install() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo install rtk", &[]),
            Some("rtk cargo install rtk".into())
        );
    }

    #[test]
    fn test_rewrite_kubectl_describe() {
        assert_eq!(
            rewrite_command_no_prefixes("kubectl describe pod mypod", &[]),
            Some("rtk kubectl describe pod mypod".into())
        );
    }

    #[test]
    fn test_rewrite_docker_run() {
        assert_eq!(
            rewrite_command_no_prefixes("docker run --rm ubuntu bash", &[]),
            Some("rtk docker run --rm ubuntu bash".into())
        );
    }

    #[test]
    fn test_rewrite_bun_x_space_form() {
        assert_eq!(
            rewrite_command_no_prefixes("bun x tsc --noEmit", &[]),
            Some("rtk bun x tsc --noEmit".into())
        );
    }

    /// Status and savings a rule assigns to a command, for the passthrough
    /// accounting tests below.
    fn status_and_savings(cmd: &str) -> (RtkStatus, f64) {
        match classify_command(cmd) {
            Classification::Supported {
                status,
                estimated_savings_pct,
                ..
            } => (status, estimated_savings_pct),
            other => panic!("expected Supported for {cmd}, got {other:?}"),
        }
    }

    #[test]
    fn test_deno_pattern_does_not_match_subcommand_prefixes() {
        // Without a terminator, "deno taskfoo" matches the "task" alternative.
        assert_eq!(rewrite_command_no_prefixes("deno taskfoo", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("deno testify", &[]), None);
        assert_eq!(
            rewrite_command_no_prefixes("deno task build", &[]),
            Some("rtk deno task build".into())
        );
    }

    /// A rule's word ends at a space, a tab, a newline, the end of the line or
    /// a metacharacter glued to it, never at a `\r`, a vertical tab, a form
    /// feed, a non-breaking space or punctuation inside the word. The built-in
    /// TOML filter a rule mirrors ends its words the same way, so neither
    /// takes the command.
    #[test]
    fn test_rule_words_end_at_ifs() {
        for (cmd, expected) in [
            ("brew install\r", None),
            ("brew install foo\r", Some("rtk brew install foo\r")),
            ("make\r", None),
            ("make\x0b-j4", None),
            ("du\u{a0}-sh", None),
            ("helm-docs", None),
            ("ansible-playbook-grapher site.yml", None),
            ("dotnet build-server shutdown", None),
            ("bun install\x0c", None),
            ("deno test\r", None),
            ("mvn install:install-file -Dfile=a.jar", None),
            ("mvn test-compile", Some("rtk mvn test-compile")),
            (
                "mvnd clean test-compile",
                Some("rtk mvnd clean test-compile"),
            ),
            ("make>/dev/null", Some("rtk make>/dev/null")),
            ("helm list", Some("rtk helm list")),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                expected.map(String::from),
                "{cmd:?}"
            );
        }

        // Classification reads a segment with its redirects kept.
        for cmd in ["make>build.log", "brew install jq 2>&1", "du -sh>/dev/null"] {
            assert!(
                matches!(classify_command(cmd), Classification::Supported { .. }),
                "{cmd:?}: {:?}",
                classify_command(cmd)
            );
        }
        for cmd in ["make\r", "helm-docs", "brew install\u{a0}"] {
            assert!(
                !matches!(classify_command(cmd), Classification::Supported { .. }),
                "{cmd:?}"
            );
        }
    }

    #[test]
    fn test_passthrough_subcommands_claim_no_savings() {
        // These run unfiltered, so discover must not credit them with the
        // rule's headline savings. Asserting the percentage matters as much as
        // the status: the two are separate fields and only the percentage
        // reaches the projection.
        for cmd in [
            "deno install npm:cowsay",
            "deno run main.ts",
            "deno task build",
            "bun pm cache rm",
            "bun run dev",
            "bun build ./index.ts",
            "deno compile m.ts",
            "cargo fmt",
        ] {
            let (status, savings) = status_and_savings(cmd);
            assert_eq!(status, RtkStatus::Passthrough, "{cmd}");
            assert_eq!(savings, 0.0, "{cmd}");
        }

        // The filtered forms are still credited.
        let (status, savings) = status_and_savings("bun pm ls");
        assert_eq!(status, RtkStatus::Existing);
        assert_eq!(savings, 70.0);
        let (status, savings) = status_and_savings("deno test");
        assert_eq!(status, RtkStatus::Existing);
        assert_eq!(savings, 90.0);
    }

    #[test]
    fn test_rewrite_bun_unknown_subcommand_untouched() {
        assert_eq!(rewrite_command_no_prefixes("bun xtask build", &[]), None);
    }

    #[test]
    fn test_classify_swift_test() {
        assert!(matches!(
            classify_command("swift test"),
            Classification::Supported {
                rtk_equivalent: "rtk swift",
                category: "Build",
                estimated_savings_pct: 90.0,
                status: RtkStatus::Existing,
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_swift_test() {
        assert_eq!(
            rewrite_command_no_prefixes("swift test --parallel", &[]),
            Some("rtk swift test --parallel".into())
        );
    }

    // --- #336: docker compose supported subcommands rewritten, unsupported skipped ---

    #[test]
    fn test_rewrite_docker_compose_ps() {
        assert_eq!(
            rewrite_command_no_prefixes("docker compose ps", &[]),
            Some("rtk docker compose ps".into())
        );
    }

    #[test]
    fn test_rewrite_docker_compose_logs() {
        assert_eq!(
            rewrite_command_no_prefixes("docker compose logs web", &[]),
            Some("rtk docker compose logs web".into())
        );
    }

    #[test]
    fn test_rewrite_docker_compose_build() {
        assert_eq!(
            rewrite_command_no_prefixes("docker compose build", &[]),
            Some("rtk docker compose build".into())
        );
    }

    #[test]
    fn test_rewrite_docker_compose_up_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("docker compose up -d", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_docker_compose_down_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("docker compose down", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_docker_compose_config_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("docker compose -f foo.yaml config --services", &[]),
            None
        );
    }

    // --- AWS / psql (PR #216) ---

    #[test]
    fn test_classify_aws() {
        assert!(matches!(
            classify_command("aws s3 ls"),
            Classification::Supported {
                rtk_equivalent: "rtk aws",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_aws_ec2() {
        assert!(matches!(
            classify_command("aws ec2 describe-instances"),
            Classification::Supported {
                rtk_equivalent: "rtk aws",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_psql() {
        assert!(matches!(
            classify_command("psql -U postgres"),
            Classification::Supported {
                rtk_equivalent: "rtk psql",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_psql_url() {
        assert!(matches!(
            classify_command("psql postgres://localhost/mydb"),
            Classification::Supported {
                rtk_equivalent: "rtk psql",
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_aws() {
        assert_eq!(
            rewrite_command_no_prefixes("aws s3 ls", &[]),
            Some("rtk aws s3 ls".into())
        );
    }

    #[test]
    fn test_rewrite_aws_ec2() {
        assert_eq!(
            rewrite_command_no_prefixes("aws ec2 describe-instances --region us-east-1", &[]),
            Some("rtk aws ec2 describe-instances --region us-east-1".into())
        );
    }

    #[test]
    fn test_rewrite_psql() {
        assert_eq!(
            rewrite_command_no_prefixes("psql -U postgres -d mydb", &[]),
            Some("rtk psql -U postgres -d mydb".into())
        );
    }

    // --- Python tooling ---

    #[test]
    fn test_classify_ruff_check() {
        assert!(matches!(
            classify_command("ruff check ."),
            Classification::Supported {
                rtk_equivalent: "rtk ruff",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_ruff_format() {
        assert!(matches!(
            classify_command("ruff format src/"),
            Classification::Supported {
                rtk_equivalent: "rtk ruff",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_sqlfluff_lint() {
        assert!(matches!(
            classify_command("sqlfluff lint models/"),
            Classification::Supported {
                rtk_equivalent: "rtk sqlfluff",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_pytest() {
        assert!(matches!(
            classify_command("pytest tests/"),
            Classification::Supported {
                rtk_equivalent: "rtk pytest",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_python_m_pytest() {
        assert!(matches!(
            classify_command("python -m pytest tests/"),
            Classification::Supported {
                rtk_equivalent: "rtk pytest",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_pip_list() {
        assert!(matches!(
            classify_command("pip list"),
            Classification::Supported {
                rtk_equivalent: "rtk pip",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_uv_pip_list() {
        assert!(matches!(
            classify_command("uv pip list"),
            Classification::Supported {
                rtk_equivalent: "rtk pip",
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_ruff_check() {
        assert_eq!(
            rewrite_command_no_prefixes("ruff check .", &[]),
            Some("rtk ruff check .".into())
        );
    }

    #[test]
    fn test_rewrite_ruff_format() {
        assert_eq!(
            rewrite_command_no_prefixes("ruff format src/", &[]),
            Some("rtk ruff format src/".into())
        );
    }

    #[test]
    fn test_rewrite_sqlfluff_lint() {
        assert_eq!(
            rewrite_command_no_prefixes("sqlfluff lint models/", &[]),
            Some("rtk sqlfluff lint models/".into())
        );
    }

    #[test]
    fn test_rewrite_pytest() {
        assert_eq!(
            rewrite_command_no_prefixes("pytest tests/", &[]),
            Some("rtk pytest tests/".into())
        );
    }

    #[test]
    fn test_rewrite_python_m_pytest() {
        assert_eq!(
            rewrite_command_no_prefixes("python -m pytest -x tests/", &[]),
            Some("rtk pytest -x tests/".into())
        );
    }

    #[test]
    fn test_rewrite_uv_run_pytest() {
        assert_eq!(
            rewrite_command_no_prefixes("uv run pytest tests/", &[]),
            Some("uv run rtk pytest tests/".into())
        );
    }

    #[test]
    fn test_rewrite_env_uv_run_pytest() {
        assert_eq!(
            rewrite_command_no_prefixes("PYTHONPATH=. uv run pytest tests/", &[]),
            Some("PYTHONPATH=. uv run rtk pytest tests/".into())
        );
    }

    #[test]
    fn test_rewrite_uv_run_python_m_pytest() {
        assert_eq!(
            rewrite_command_no_prefixes("uv run python -m pytest -q", &[]),
            Some("uv run rtk pytest -q".into())
        );
    }

    #[test]
    fn test_rewrite_uv_run_supported_inner_command() {
        assert_eq!(
            rewrite_command_no_prefixes("uv run ruff check .", &[]),
            Some("uv run rtk ruff check .".into())
        );
    }

    #[test]
    fn test_rewrite_uv_run_options_are_passed_through() {
        assert_eq!(
            rewrite_command_no_prefixes("uv run --unknown pytest tests/", &[]),
            Some("rtk uv run --unknown pytest tests/".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("uv run -m pytest -q", &[]),
            Some("rtk uv run -m pytest -q".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("uv run --module pytest -q", &[]),
            Some("rtk uv run --module pytest -q".into())
        );
    }

    #[test]
    fn test_rewrite_pip_list() {
        assert_eq!(
            rewrite_command_no_prefixes("pip list", &[]),
            Some("rtk pip list".into())
        );
    }

    #[test]
    fn test_rewrite_pip_outdated() {
        assert_eq!(
            rewrite_command_no_prefixes("pip outdated", &[]),
            Some("rtk pip outdated".into())
        );
    }

    #[test]
    fn test_rewrite_uv_pip_list() {
        assert_eq!(
            rewrite_command_no_prefixes("uv pip list", &[]),
            Some("rtk pip list".into())
        );
    }

    #[test]
    fn test_classify_uv_run() {
        let commands = vec![
            "uv run python script.py",
            "uv run pytest",
            "uv run ruff check",
            "uv run --project backend --extra dev python script.py",
        ];

        for command in commands {
            assert!(
                matches!(
                    classify_command(command),
                    Classification::Supported {
                        rtk_equivalent: "rtk uv",
                        ..
                    }
                ),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_shell_keyword_prefix_does_not_fall_through_to_whole_string() {
        // `rtk exec date` would be unspawnable, so an unfiltered inner command
        // must drop the rewrite rather than re-test the prefixed string.
        for cmd in [
            "exec somethingunfiltered",
            "noglob somethingunfiltered",
            "command somethingunfiltered",
            "builtin somethingunfiltered",
            "nocorrect somethingunfiltered",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                None,
                "Failed for command: {}",
                cmd
            );
        }
    }

    #[test]
    fn test_rewrite_uv_run() {
        let cases = vec![
            ("uv run pytest", "uv run rtk pytest"),
            ("uv run ruff check", "uv run rtk ruff check"),
            ("uv run python script.py", "rtk uv run python script.py"),
            (
                "uv run --project backend --extra dev python script.py",
                "rtk uv run --project backend --extra dev python script.py",
            ),
        ];

        for (command, expected) in cases {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]),
                Some(expected.to_string()),
                "Failed for command: {}",
                command
            );
        }
    }

    // --- Go tooling ---

    #[test]
    fn test_classify_go_test() {
        assert!(matches!(
            classify_command("go test ./..."),
            Classification::Supported {
                rtk_equivalent: "rtk go",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_go_build() {
        assert!(matches!(
            classify_command("go build ./..."),
            Classification::Supported {
                rtk_equivalent: "rtk go",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_go_vet() {
        assert!(matches!(
            classify_command("go vet ./..."),
            Classification::Supported {
                rtk_equivalent: "rtk go",
                ..
            }
        ));
    }

    #[test]
    fn test_golangci_global_grammar_matches_its_table() {
        use crate::core::arg_tokenizer::{TokenKind, ValueSpec, assert_takes_value_table};
        assert_takes_value_table(
            &GOLANGCI_GLOBAL_GRAMMAR,
            &[
                (
                    TokenKind::Long,
                    &[
                        "color",
                        "config",
                        "cpu-profile-path",
                        "mem-profile-path",
                        "trace-path",
                    ],
                    Some(ValueSpec::value().claiming_dash_dash()),
                ),
                (
                    TokenKind::Short,
                    &["c"],
                    Some(ValueSpec::solo_only().claiming_dash_dash()),
                ),
            ],
        );
    }

    /// The full grammar of `parse_golangci_run_parts`, pinned case by case: what the
    /// hand-rolled scan this function replaced produced for each of these inputs.
    #[test]
    fn test_golangci_run_parts_grammar() {
        let cases: &[(&str, Option<(&str, &str)>)] = &[
            ("golangci-lint run", Some(("", "run"))),
            ("golangci-lint run ./...", Some(("", "run ./..."))),
            ("golangci run ./...", Some(("", "run ./..."))),
            ("golangci-lint -v run ./...", Some(("-v", "run ./..."))),
            (
                "golangci-lint --color never run ./...",
                Some(("--color never", "run ./...")),
            ),
            (
                "golangci-lint --color=never run ./...",
                Some(("--color=never", "run ./...")),
            ),
            (
                "golangci-lint --config=foo.yml run ./...",
                Some(("--config=foo.yml", "run ./...")),
            ),
            (
                "golangci-lint --config= run ./...",
                Some(("--config=", "run ./...")),
            ),
            (
                "golangci-lint -c a.yml run ./...",
                Some(("-c a.yml", "run ./...")),
            ),
            // Quoted value with a space, and an unquoted glob: both stay one word.
            (
                r#"golangci-lint --config "a path/x.yml" run ./..."#,
                Some((r#"--config "a path/x.yml""#, "run ./...")),
            ),
            (
                "golangci-lint --config *.yml run ./...",
                Some(("--config *.yml", "run ./...")),
            ),
            // Cobra rejects a value-taking shorthand inside a cluster, so `-vc` does not
            // swallow a.yml -- which then reads as the subcommand and isn't `run`.
            ("golangci-lint -vc a.yml run ./...", None),
            (
                "golangci-lint -cfoo.yml run ./...",
                Some(("-cfoo.yml", "run ./...")),
            ),
            (
                "golangci-lint --trace-path p run",
                Some(("--trace-path p", "run")),
            ),
            (
                "golangci-lint --mem-profile-path p --cpu-profile-path q run ./...",
                Some(("--mem-profile-path p --cpu-profile-path q", "run ./...")),
            ),
            (
                "golangci-lint -v -c a.yml run ./... --fix",
                Some(("-v -c a.yml", "run ./... --fix")),
            ),
            // pflag reads the `--` as --config's value, not as an end-of-options boundary.
            (
                "golangci-lint --config -- run ./...",
                Some(("--config --", "run ./...")),
            ),
            // A bare "-" is flag-like, not a subcommand.
            ("golangci-lint - run ./...", Some(("-", "run ./..."))),
            ("golangci-lint -- run ./...", None),
            ("golangci-lint --unknown value run ./...", None),
            ("golangci-lint --config", None),
            ("golangci-lint --config a.yml version", None),
            ("golangci-lint version", None),
            ("golangci-lint fmt", None),
            ("golangci-lint", None),
            ("go build ./...", None),
        ];

        for (cmd, expected) in cases {
            let actual = parse_golangci_run_parts(cmd).map(|p| (p.global_segment, p.run_segment));
            assert_eq!(actual, *expected, "parse of {cmd:?}");
        }
    }

    #[test]
    fn test_classify_golangci_lint() {
        assert!(matches!(
            classify_command("golangci-lint run"),
            Classification::Supported {
                rtk_equivalent: "rtk golangci-lint run",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_golangci_lint_with_flag_before_run() {
        assert!(matches!(
            classify_command("golangci-lint -v run ./..."),
            Classification::Supported {
                rtk_equivalent: "rtk golangci-lint run",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_golangci_lint_with_value_flag_before_run() {
        assert!(matches!(
            classify_command("golangci-lint --color never run ./..."),
            Classification::Supported {
                rtk_equivalent: "rtk golangci-lint run",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_golangci_lint_with_inline_value_flag_before_run() {
        assert!(matches!(
            classify_command("golangci-lint --color=never run ./..."),
            Classification::Supported {
                rtk_equivalent: "rtk golangci-lint run",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_golangci_lint_with_quoted_value_flag_before_run() {
        // A quoted global-flag value containing a space (`--config "a path/x.yml"`)
        // The space inside the quotes does not split the value: `--config` and
        // `"a path/x.yml"` are two words, so `run` is found after them.
        assert!(matches!(
            classify_command(r#"golangci-lint --config "a path/x.yml" run ./..."#),
            Classification::Supported {
                rtk_equivalent: "rtk golangci-lint run",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_golangci_lint_quoted_subcommand_is_not_rewritten() {
        // The lexer's words keep their quotes, so a quoted `run` never equals the
        // keyword. Passthrough (unfiltered but correct), not a misrewrite.
        assert!(!matches!(
            classify_command(r#"golangci-lint "run" ./..."#),
            Classification::Supported { .. }
        ));
    }

    #[test]
    fn test_classify_golangci_lint_with_unquoted_glob_value_flag_before_run() {
        // An UNQUOTED global-flag value containing a shell metacharacter
        // (`--config *.yml`) must also stay one word. Routing this through the
        // full shell tokenize() (rather than a quote-aware but syntax-blind
        // word splitter) regressed this: tokenize() treats `*` as its own
        // Shellism token even outside quotes, splitting "*.yml" into "*" and
        // ".yml" and desyncing the flag-value-skip loop, which then reads
        // ".yml" where it expects "run" and misclassifies the whole command as
        // Unsupported.
        assert!(matches!(
            classify_command("golangci-lint --config *.yml run ./..."),
            Classification::Supported {
                rtk_equivalent: "rtk golangci-lint run",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_golangci_lint_with_inline_config_flag_before_run() {
        assert!(matches!(
            classify_command("golangci-lint --config=foo.yml run ./..."),
            Classification::Supported {
                rtk_equivalent: "rtk golangci-lint run",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_golangci_lint_bare_is_not_compact_wrapper() {
        assert!(!matches!(
            classify_command("golangci-lint"),
            Classification::Supported {
                rtk_equivalent: "rtk golangci-lint run",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_golangci_lint_other_subcommand_is_not_compact_wrapper() {
        assert!(!matches!(
            classify_command("golangci-lint version"),
            Classification::Supported {
                rtk_equivalent: "rtk golangci-lint run",
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_go_test() {
        assert_eq!(
            rewrite_command_no_prefixes("go test ./...", &[]),
            Some("rtk go test ./...".into())
        );
    }

    #[test]
    fn test_rewrite_go_build() {
        assert_eq!(
            rewrite_command_no_prefixes("go build ./...", &[]),
            Some("rtk go build ./...".into())
        );
    }

    #[test]
    fn test_rewrite_go_vet() {
        assert_eq!(
            rewrite_command_no_prefixes("go vet ./...", &[]),
            Some("rtk go vet ./...".into())
        );
    }

    #[test]
    fn test_rewrite_golangci_lint() {
        assert_eq!(
            rewrite_command_no_prefixes("golangci-lint run ./...", &[]),
            Some("rtk golangci-lint run ./...".into())
        );
    }

    #[test]
    fn test_rewrite_golangci_lint_keeps_trailing_redirects() {
        // The redirect belongs to the shell, not to golangci-lint: dropping it
        // sends output meant for a file or /dev/null to the terminal.
        for (input, expected) in [
            ("golangci-lint run 2>&1", "rtk golangci-lint run 2>&1"),
            (
                "golangci-lint run ./... >/dev/null",
                "rtk golangci-lint run ./... >/dev/null",
            ),
            (
                "golangci-lint run 2>/dev/null",
                "rtk golangci-lint run 2>/dev/null",
            ),
            (
                "golangci-lint run &>/dev/null",
                "rtk golangci-lint run &>/dev/null",
            ),
            (
                "FOO=1 golangci-lint run 2>&1",
                "FOO=1 rtk golangci-lint run 2>&1",
            ),
            (
                "golangci-lint --color never run ./... 2>&1",
                "rtk golangci-lint --color never run ./... 2>&1",
            ),
            (
                "golangci-lint run ./... 2>&1 | tail -5",
                "rtk golangci-lint run ./... 2>&1 | tail -5",
            ),
            // No space before the redirect: the boundary is kept exactly as
            // typed, so a word ending in digits is not turned into a
            // descriptor number and vice versa.
            (
                "golangci-lint run -c x.yml>/dev/null",
                "rtk golangci-lint run -c x.yml>/dev/null",
            ),
            (
                "golangci-lint run ${PKG}2>/dev/null",
                "rtk golangci-lint run ${PKG}2>/dev/null",
            ),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(input, &[]).as_deref(),
                Some(expected),
                "{input}"
            );
        }
    }

    #[test]
    fn test_rewrite_supported_commands_reattach_redirects_as_typed() {
        for (input, expected) in [
            (
                "git status ${PKG}2>/dev/null",
                Some("rtk git status ${PKG}2>/dev/null"),
            ),
            ("git status 2>&1", Some("rtk git status 2>&1")),
            // gh's structured-output flags still skip the rewrite with a redirect.
            ("gh pr list --json number 2>&1", None),
            (
                "vendor/bin/phpunit tests 2>&1",
                Some("rtk phpunit tests 2>&1"),
            ),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(input, &[]).as_deref(),
                expected,
                "{input}"
            );
        }
    }

    #[test]
    fn test_rewrite_golangci_lint_with_flag_before_run() {
        assert_eq!(
            rewrite_command_no_prefixes("golangci-lint -v run ./...", &[]),
            Some("rtk golangci-lint -v run ./...".into())
        );
    }

    #[test]
    fn test_rewrite_golangci_lint_with_value_flag_before_run() {
        assert_eq!(
            rewrite_command_no_prefixes("golangci-lint --color never run ./...", &[]),
            Some("rtk golangci-lint --color never run ./...".into())
        );
    }

    #[test]
    fn test_rewrite_golangci_lint_with_inline_value_flag_before_run() {
        assert_eq!(
            rewrite_command_no_prefixes("golangci-lint --color=never run ./...", &[]),
            Some("rtk golangci-lint --color=never run ./...".into())
        );
    }

    #[test]
    fn test_rewrite_golangci_lint_with_inline_config_flag_before_run() {
        assert_eq!(
            rewrite_command_no_prefixes("golangci-lint --config=foo.yml run ./...", &[]),
            Some("rtk golangci-lint --config=foo.yml run ./...".into())
        );
    }

    #[test]
    fn test_rewrite_env_prefixed_golangci_lint_with_value_flag_before_run() {
        assert_eq!(
            rewrite_command_no_prefixes("FOO=1 golangci-lint --color never run ./...", &[]),
            Some("FOO=1 rtk golangci-lint --color never run ./...".into())
        );
    }

    #[test]
    fn test_rewrite_env_prefixed_golangci_lint_with_inline_value_flag_before_run() {
        assert_eq!(
            rewrite_command_no_prefixes("FOO=1 golangci-lint --color=never run ./...", &[]),
            Some("FOO=1 rtk golangci-lint --color=never run ./...".into())
        );
    }

    #[test]
    fn test_rewrite_bare_golangci_lint_skips_compact_wrapper() {
        assert_eq!(rewrite_command_no_prefixes("golangci-lint", &[]), None);
    }

    #[test]
    fn test_rewrite_other_golangci_lint_subcommand_skips_compact_wrapper() {
        assert_eq!(
            rewrite_command_no_prefixes("golangci-lint version", &[]),
            None
        );
    }

    // --- JS/TS tooling ---

    #[test]
    fn test_classify_lint() {
        let commands = vec![
            "npm exec biome",
            "npm exec eslint",
            "npm rum biome",
            "npm rum eslint",
            "npm rum lint",
            "npm run biome",
            "npm run eslint",
            "npm run lint",
            "npm run-script biome",
            "npm run-script eslint",
            "npm run-script lint",
            "npm urn biome",
            "npm urn eslint",
            "npm urn lint",
            "npm x biome",
            "npm x eslint",
            "pnpm dlx biome",
            "pnpm dlx eslint",
            "pnpm exec biome",
            "pnpm exec eslint",
            "pnpm run biome",
            "pnpm run eslint",
            "pnpm run lint",
            "pnpm run-script biome",
            "pnpm run-script eslint",
            "pnpm run-script lint",
            "npm biome",
            "npm eslint",
            "npm lint",
            "npx biome",
            "npx eslint",
            "npx lint",
            "pnpm biome",
            "pnpm eslint",
            "pnpm lint",
            "pnpx biome",
            "pnpx eslint",
            "pnpx lint",
            "biome",
            "eslint",
            "lint",
        ];
        for command in commands {
            assert!(
                matches!(
                    classify_command(command),
                    Classification::Supported {
                        rtk_equivalent: "rtk lint",
                        ..
                    }
                ),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_lint() {
        let commands = vec![
            "npm exec biome",
            "npm exec eslint",
            "npm rum biome",
            "npm rum eslint",
            "npm rum lint",
            "npm run biome",
            "npm run eslint",
            "npm run lint",
            "npm run-script biome",
            "npm run-script eslint",
            "npm run-script lint",
            "npm urn biome",
            "npm urn eslint",
            "npm urn lint",
            "npm x biome",
            "npm x eslint",
            "pnpm dlx biome",
            "pnpm dlx eslint",
            "pnpm exec biome",
            "pnpm exec eslint",
            "pnpm run biome",
            "pnpm run eslint",
            "pnpm run lint",
            "pnpm run-script biome",
            "pnpm run-script eslint",
            "pnpm run-script lint",
            "npm biome",
            "npm eslint",
            "npm lint",
            "npx biome",
            "npx eslint",
            "npx lint",
            "pnpm biome",
            "pnpm eslint",
            "pnpm lint",
            "pnpx biome",
            "pnpx eslint",
            "pnpx lint",
            "biome",
            "eslint",
            "lint",
        ];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]),
                Some("rtk lint".into()),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_classify_jest() {
        let commands = vec![
            "jest run",
            "jest",
            "npm exec jest run",
            "npm exec jest",
            "npm jest run",
            "npm jest",
            "npm rum jest run",
            "npm rum jest",
            "npm run jest run",
            "npm run jest",
            "npm run-script jest run",
            "npm run-script jest",
            "npm urn jest run",
            "npm urn jest",
            "npm x jest run",
            "npm x jest",
            "npx jest run",
            "npx jest",
            "pnpm dlx jest run",
            "pnpm dlx jest",
            "pnpm exec jest run",
            "pnpm exec jest",
            "pnpm jest run",
            "pnpm jest",
            "pnpm run jest run",
            "pnpm run jest",
            "pnpm run-script jest run",
            "pnpm run-script jest",
            "pnpx jest run",
            "pnpx jest",
        ];
        for command in commands {
            assert!(
                matches!(
                    classify_command(command),
                    Classification::Supported {
                        rtk_equivalent: "rtk jest",
                        ..
                    }
                ),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_jest() {
        let commands = vec![
            "jest run",
            "jest",
            "npm exec jest run",
            "npm exec jest",
            "npm jest run",
            "npm jest",
            "npm rum jest run",
            "npm rum jest",
            "npm run jest run",
            "npm run jest",
            "npm run-script jest run",
            "npm run-script jest",
            "npm urn jest run",
            "npm urn jest",
            "npm x jest run",
            "npm x jest",
            "npx jest run",
            "npx jest",
            "pnpm dlx jest run",
            "pnpm dlx jest",
            "pnpm exec jest run",
            "pnpm exec jest",
            "pnpm jest run",
            "pnpm jest",
            "pnpm run jest run",
            "pnpm run jest",
            "pnpm run-script jest run",
            "pnpm run-script jest",
            "pnpx jest run",
            "pnpx jest",
        ];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]),
                Some("rtk jest".into()),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_classify_vitest() {
        let commands = vec![
            "npm exec vitest run",
            "npm exec vitest",
            "npm rum vitest run",
            "npm rum vitest",
            "npm run vitest run",
            "npm run vitest",
            "npm run-script vitest run",
            "npm run-script vitest",
            "npm urn vitest run",
            "npm urn vitest",
            "npm vitest run",
            "npm vitest",
            "npm x vitest run",
            "npm x vitest",
            "npx vitest run",
            "npx vitest",
            "pnpm dlx vitest run",
            "pnpm dlx vitest",
            "pnpm exec vitest run",
            "pnpm exec vitest",
            "pnpm run vitest run",
            "pnpm run vitest",
            "pnpm run-script vitest run",
            "pnpm run-script vitest",
            "pnpm vitest run",
            "pnpm vitest",
            "pnpx vitest run",
            "pnpx vitest",
            "vitest run",
            "vitest",
        ];
        for command in commands {
            assert!(
                matches!(
                    classify_command(command),
                    Classification::Supported {
                        rtk_equivalent: "rtk vitest",
                        ..
                    }
                ),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_vitest() {
        let commands = vec![
            "npm exec vitest run",
            "npm exec vitest",
            "npm rum vitest run",
            "npm rum vitest",
            "npm run vitest run",
            "npm run vitest",
            "npm run-script vitest run",
            "npm run-script vitest",
            "npm urn vitest run",
            "npm urn vitest",
            "npm vitest run",
            "npm vitest",
            "npm x vitest run",
            "npm x vitest",
            "npx vitest run",
            "npx vitest",
            "pnpm dlx vitest run",
            "pnpm dlx vitest",
            "pnpm exec vitest run",
            "pnpm exec vitest",
            "pnpm run vitest run",
            "pnpm run vitest",
            "pnpm run-script vitest run",
            "pnpm run-script vitest",
            "pnpm vitest run",
            "pnpm vitest",
            "pnpx vitest run",
            "pnpx vitest",
            "vitest run",
            "vitest",
        ];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]),
                Some("rtk vitest".into()),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_classify_prisma() {
        let commands = vec![
            "npm exec prisma",
            "npm rum prisma",
            "npm run prisma",
            "npm run-script prisma",
            "npm urn prisma",
            "npm x prisma",
            "pnpm dlx prisma",
            "pnpm exec prisma",
            "pnpm run prisma",
            "pnpm run-script prisma",
            "npm prisma",
            "npx prisma",
            "pnpm prisma",
            "pnpx prisma",
            "prisma",
        ];
        for command in commands {
            assert!(
                matches!(
                    classify_command(format!("{command} migrate dev").as_str()),
                    Classification::Supported {
                        rtk_equivalent: "rtk prisma",
                        ..
                    }
                ),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_prisma() {
        let commands = vec![
            "npm exec prisma",
            "npm rum prisma",
            "npm run prisma",
            "npm run-script prisma",
            "npm urn prisma",
            "npm x prisma",
            "pnpm dlx prisma",
            "pnpm exec prisma",
            "pnpm run prisma",
            "pnpm run-script prisma",
            "npm prisma",
            "npx prisma",
            "pnpm prisma",
            "pnpx prisma",
            "prisma",
        ];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(format!("{command} migrate dev").as_str(), &[]),
                Some("rtk prisma migrate dev".into()),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_prettier() {
        let commands = vec![
            "npm exec prettier",
            "npm rum prettier",
            "npm run prettier",
            "npm run-script prettier",
            "npm urn prettier",
            "npm x prettier",
            "pnpm dlx prettier",
            "pnpm exec prettier",
            "pnpm run prettier",
            "pnpm run-script prettier",
            "npm prettier",
            "npx prettier",
            "pnpm prettier",
            "pnpx prettier",
            "prettier",
        ];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(format!("{command} --check src/").as_str(), &[]),
                Some("rtk prettier --check src/".into()),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_pnpm_command() {
        let commands = vec![
            "exec",
            "i",
            "install",
            "list",
            "ls",
            "outdated",
            "run",
            "run-script",
        ];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(format!("pnpm {command}").as_str(), &[]),
                Some(format!("rtk pnpm {command}")),
                "Failed for command: pnpm {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_npm_bare_subcommand() {
        let commands = vec!["exec", "run", "run-script", "x"];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(format!("npm {command}").as_str(), &[]),
                Some(format!("rtk npm {command}")),
                "Failed for bare command: npm {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_npm_with_args() {
        assert_eq!(
            rewrite_command_no_prefixes("npm run test", &[]),
            Some("rtk npm run test".to_string()),
        );
        assert_eq!(
            rewrite_command_no_prefixes("npm exec vitest", &[]),
            Some("rtk vitest".to_string()),
        );
    }

    #[test]
    fn test_rewrite_npx() {
        assert_eq!(
            rewrite_command_no_prefixes("npx svgo", &[]),
            Some("rtk npx svgo".to_string()),
        );
    }

    // --- Gradle ---

    #[test]
    fn test_classify_gradlew() {
        assert!(matches!(
            classify_command("./gradlew assembleDebug"),
            Classification::Supported {
                rtk_equivalent: "rtk gradlew",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_gradlew_no_dot_slash() {
        assert!(matches!(
            classify_command("gradlew build"),
            Classification::Supported {
                rtk_equivalent: "rtk gradlew",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_gradlew_bat() {
        assert!(matches!(
            classify_command("gradlew.bat clean"),
            Classification::Supported {
                rtk_equivalent: "rtk gradlew",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_gradle() {
        assert!(matches!(
            classify_command("gradle build"),
            Classification::Supported {
                rtk_equivalent: "rtk gradlew",
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_gradlew() {
        assert_eq!(
            rewrite_command_no_prefixes("./gradlew assembleDebug", &[]),
            Some("rtk gradlew assembleDebug".into())
        );
    }

    #[test]
    fn test_rewrite_gradlew_no_dot_slash() {
        assert_eq!(
            rewrite_command_no_prefixes("gradlew build", &[]),
            Some("rtk gradlew build".into())
        );
    }

    #[test]
    fn test_rewrite_gradlew_bat() {
        assert_eq!(
            rewrite_command_no_prefixes("gradlew.bat clean", &[]),
            Some("rtk gradlew clean".into())
        );
    }

    #[test]
    fn test_rewrite_gradle() {
        assert_eq!(
            rewrite_command_no_prefixes("gradle build", &[]),
            Some("rtk gradlew build".into())
        );
    }

    #[test]
    fn test_rewrite_gradlew_test_savings() {
        assert_eq!(
            classify_command("./gradlew test"),
            Classification::Supported {
                rule: rule_of("rtk gradlew"),
                rtk_equivalent: "rtk gradlew",
                category: "Build",
                estimated_savings_pct: 90.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_rewrite_sbt_test_only() {
        assert_eq!(
            rewrite_command_no_prefixes("sbt testOnly com.example.MySpec", &[]),
            Some("rtk sbt testOnly com.example.MySpec".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes(r#"sbt "testOnly com.example.MySpec""#, &[]),
            Some(r#"rtk sbt "testOnly com.example.MySpec""#.into())
        );
        assert_eq!(
            rewrite_command_no_prefixes(r#"sbt "testOnly *MySpec -- -z foo""#, &[]),
            Some(r#"rtk sbt "testOnly *MySpec -- -z foo""#.into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("sbt testQuick", &[]),
            Some("rtk sbt testQuick".into())
        );
    }

    #[test]
    fn test_rewrite_sbt_does_not_match_unrelated_tasks() {
        assert_eq!(rewrite_command_no_prefixes("sbt testify", &[]), None);
        assert_eq!(
            rewrite_command_no_prefixes(r#"sbt "test:compile""#, &[]),
            None
        );
    }

    // --- Maven ---

    #[test]
    fn test_classify_mvn_test() {
        assert!(matches!(
            classify_command("mvn test"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_mvn_integration_test() {
        assert!(matches!(
            classify_command("mvn integration-test"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_mvn_flags_before_goal() {
        assert!(matches!(
            classify_command("mvn -B -DskipTests=false clean install"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_mvnw_wrapper() {
        assert!(matches!(
            classify_command("./mvnw verify"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_mvnw_cmd_wrapper() {
        assert!(matches!(
            classify_command("mvnw.cmd package"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_mvn_clean_bypassed() {
        // `clean` deliberately excluded from the alternation to avoid 0-overhead fork.
        assert!(!matches!(
            classify_command("mvn clean"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_mvn_site_bypassed() {
        assert!(!matches!(
            classify_command("mvn site"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_mvn_plugin_goal_bypassed() {
        assert!(!matches!(
            classify_command("mvn dependency:tree"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_mvn_bare_bypassed() {
        assert!(!matches!(
            classify_command("mvn"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_mvn_version_bypassed() {
        assert!(!matches!(
            classify_command("mvn --version"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_mvn_clean_install() {
        assert_eq!(
            rewrite_command_no_prefixes("mvn -B clean install", &[]),
            Some("rtk mvn -B clean install".into())
        );
    }

    #[test]
    fn test_rewrite_mvnw_test() {
        assert_eq!(
            rewrite_command_no_prefixes("./mvnw test", &[]),
            Some("rtk mvn test".into())
        );
    }

    /// rtk-ai/rtk#3184 — `mvnd` must route to `rtk mvnd`, never `rtk mvn`,
    /// so the daemon binary is the one that actually runs.
    #[test]
    fn test_rewrite_mvnd_clean_install() {
        assert_eq!(
            rewrite_command_no_prefixes("mvnd clean install", &[]),
            Some("rtk mvnd clean install".into())
        );
    }

    #[test]
    fn test_classify_mvnd_test() {
        assert!(matches!(
            classify_command("mvnd test"),
            Classification::Supported {
                rtk_equivalent: "rtk mvnd",
                ..
            }
        ));
    }

    /// Upstream PR #3199 review, finding 5 — `mvnd.cmd` (mvnd's Windows
    /// wrapper) must classify and rewrite to `rtk mvnd`, mirroring how the
    /// mvn rule handles `mvnw.cmd`. `mvnd` alone stops at the `.`, where
    /// `[ \t\n]+(compile|...)` cannot follow, so the pattern names
    /// `mvnd.cmd` itself.
    #[test]
    fn test_classify_mvnd_cmd_wrapper() {
        assert!(matches!(
            classify_command("mvnd.cmd package"),
            Classification::Supported {
                rtk_equivalent: "rtk mvnd",
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_mvnd_cmd_clean_install() {
        assert_eq!(
            rewrite_command_no_prefixes("mvnd.cmd clean install", &[]),
            Some("rtk mvnd clean install".into())
        );
    }

    // --- Compound operator edge cases ---

    #[test]
    fn test_rewrite_compound_or() {
        // `||` fallback: left rewritten, right rewritten
        assert_eq!(
            rewrite_command_no_prefixes("cargo test || cargo build", &[]),
            Some("rtk cargo test || rtk cargo build".into())
        );
    }

    #[test]
    fn test_rewrite_compound_semicolon() {
        assert_eq!(
            rewrite_command_no_prefixes("git status; cargo test", &[]),
            Some("rtk git status; rtk cargo test".into())
        );
    }

    #[test]
    fn test_rewrite_compound_preserves_quoted_assignment_data() {
        let command = r#"D='# shellcheck disable=SC2034  # comment'; for f in hooks/*.sh; do sed -i '' -e "s|^TS_BACKUP=|${D}\nTS_BACKUP=|" "$f"; done"#;

        assert_eq!(rewrite_command_no_prefixes(command, &[]), None);
    }

    #[test]
    fn test_rewrite_compound_only_rewrites_commands_outside_assignment_quotes() {
        let command = "D='# shellcheck | git status; $(whoami)' ; cargo test";

        assert_eq!(
            rewrite_command_no_prefixes(command, &[]),
            Some("D='# shellcheck | git status; $(whoami)' ; rtk cargo test".into())
        );
    }

    #[test]
    fn test_rewrite_compound_preserves_double_quoted_assignment_data() {
        let command = r#"D="run shellcheck later"; git status"#;

        assert_eq!(
            rewrite_command_no_prefixes(command, &[]),
            Some(r#"D="run shellcheck later"; rtk git status"#.into())
        );
    }

    #[test]
    fn test_rewrite_compound_preserves_double_quoted_prose_assignment() {
        let command =
            r#"T="chore(skills): make every Pocock skill model-invocable"; echo "len=${#T}""#;

        assert_eq!(rewrite_command_no_prefixes(command, &[]), None);
    }

    #[test]
    fn test_rewrite_compound_preserves_single_quoted_prose_assignment() {
        let command = r#"T='please make a cake'; printf '%s' "$T""#;

        assert_eq!(rewrite_command_no_prefixes(command, &[]), None);
    }

    #[test]
    fn test_rewrite_compound_preserves_quoted_git_diff_with_argument() {
        let command = "X='git diff --stat'; cargo test";

        assert_eq!(
            rewrite_command_no_prefixes(command, &[]),
            Some("X='git diff --stat'; rtk cargo test".into())
        );
    }

    #[test]
    fn test_rewrite_compound_preserves_embedded_quoted_git_diff() {
        let command = "X='a git diff --stat b'; echo hi";

        assert_eq!(rewrite_command_no_prefixes(command, &[]), None);
    }

    #[test]
    fn test_rewrite_compound_preserves_bare_quoted_git_diff() {
        let command = "X='git diff'; echo hi";

        assert_eq!(rewrite_command_no_prefixes(command, &[]), None);
    }

    #[test]
    fn test_rewrite_single_preserves_inline_title_prose() {
        let command =
            r#"gh pr edit 1476 --title "chore(skills): make every Pocock skill model-invocable""#;

        assert_eq!(
            rewrite_command_no_prefixes(command, &[]),
            Some(
                r#"rtk gh pr edit 1476 --title "chore(skills): make every Pocock skill model-invocable""#
                    .into()
            )
        );
    }

    #[test]
    fn test_rewrite_compound_preserves_title_before_gh_edit() {
        let command = r#"T="chore(skills): make every Pocock skill model-invocable"; echo "len=${#T}"; [ ${#T} -le 100 ] && gh pr edit 1476 --title "$T""#;

        assert_eq!(
            rewrite_command_no_prefixes(command, &[]),
            Some(r#"T="chore(skills): make every Pocock skill model-invocable"; echo "len=${#T}"; [ ${#T} -le 100 ] && rtk gh pr edit 1476 --title "$T""#.into())
        );
    }

    #[test]
    fn test_rewrite_compound_pipe_raw_filter() {
        // Producers stay raw; only a pipeline-safe final stage is rewritten.
        assert_eq!(
            rewrite_command_no_prefixes("cargo test | grep FAILED", &[]),
            Some("cargo test | rtk grep FAILED".into())
        );
    }

    #[test]
    fn test_rewrite_compound_pipe_git_grep() {
        assert_eq!(
            rewrite_command_no_prefixes("git log -10 | grep feat", &[]),
            Some("git log -10 | rtk grep feat".into())
        );
    }

    #[test]
    fn test_rewrite_compound_four_segments() {
        assert_eq!(
            rewrite_command_no_prefixes(
                "cargo fmt --all && cargo clippy && cargo test && git status",
                &[]
            ),
            Some(
                "rtk cargo fmt --all && rtk cargo clippy && rtk cargo test && rtk git status"
                    .into()
            )
        );
    }

    #[test]
    fn test_rewrite_compound_mixed_supported_unsupported() {
        // unsupported segments stay raw
        assert_eq!(
            rewrite_command_no_prefixes("cargo test && htop", &[]),
            Some("rtk cargo test && htop".into())
        );
    }

    #[test]
    fn test_rewrite_compound_all_unsupported_returns_none() {
        // No rewrite at all: returns None
        assert_eq!(rewrite_command_no_prefixes("htop && top", &[]), None);
    }

    // --- sudo / env prefix + rewrite ---

    #[test]
    fn test_rewrite_sudo_passthrough() {
        // sudo commands are not rewritten (#146): `sudo rtk …` would fail under
        // root's secure_path / run rtk as root. They pass through unchanged.
        assert_eq!(rewrite_command_no_prefixes("sudo docker ps", &[]), None);
        assert_eq!(
            rewrite_command_no_prefixes("sudo -u root docker ps", &[]),
            None
        );
        assert_eq!(rewrite_command_no_prefixes("sudo git status", &[]), None);
        // The passthrough must also survive an env prefix in front of sudo, a bare
        // `sudo`, and must not catch `sudoedit` (#3569's motivating cases).
        assert_eq!(
            rewrite_command_no_prefixes("FOO=1 sudo docker ps", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("env FOO=1 sudo docker ps", &[]),
            None
        );
        assert_eq!(rewrite_command_no_prefixes("sudo", &[]), None);
        assert_eq!(
            rewrite_command_no_prefixes("sudoedit /etc/hosts", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_env_var_prefix() {
        assert_eq!(
            rewrite_command_no_prefixes("GIT_SSH_COMMAND=ssh git push origin main", &[]),
            Some("GIT_SSH_COMMAND=ssh rtk git push origin main".into())
        );
    }

    // --- find with native flags ---

    #[test]
    fn test_rewrite_find_with_flags() {
        assert_eq!(
            rewrite_command_no_prefixes("find . -name '*.rs' -type f", &[]),
            Some("rtk find . -name '*.rs' -type f".into())
        );
    }

    #[test]
    fn test_all_rules_are_complete() {
        for rule in RULES {
            assert!(
                !rule.pattern.is_empty(),
                "Rule '{}' has empty pattern",
                rule.rtk_cmd
            );
            assert!(!rule.rtk_cmd.is_empty(), "Rule with empty rtk_cmd found");
            assert!(
                rule.rtk_cmd.starts_with("rtk "),
                "rtk_cmd '{}' must start with 'rtk '",
                rule.rtk_cmd
            );
            assert!(
                !rule.rewrite_prefixes.is_empty(),
                "Rule '{}' has no rewrite_prefixes",
                rule.rtk_cmd
            );
        }
    }

    // --- exclude_commands (#243) ---

    #[test]
    fn test_rewrite_excludes_curl() {
        let excluded = vec!["curl".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("curl https://api.example.com/health", &excluded),
            None
        );
    }

    #[test]
    fn test_rewrite_exclude_does_not_affect_other_commands() {
        let excluded = vec!["curl".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("git status", &excluded),
            Some("rtk git status".into())
        );
    }

    #[test]
    fn test_rewrite_empty_excludes_rewrites_curl() {
        let excluded: Vec<String> = vec![];
        assert!(rewrite_command_no_prefixes("curl https://api.example.com", &excluded).is_some());
    }

    #[test]
    fn test_rewrite_compound_partial_exclude() {
        // curl excluded but git still rewrites
        let excluded = vec!["curl".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("git status && curl https://api.example.com", &excluded),
            Some("rtk git status && curl https://api.example.com".into())
        );
    }

    #[test]
    fn test_exclude_env_prefixed_command() {
        let excluded = vec!["psql".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("PGPASSWORD=postgres psql -h localhost", &excluded),
            None
        );
    }

    #[test]
    fn test_exclude_subcommand_pattern() {
        let excluded = vec!["git push".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("git push origin main", &excluded),
            None
        );
    }

    #[test]
    fn test_exclude_cargo_command_covers_toolchain_and_global_prefixes() {
        for command in [
            "cargo test",
            "cargo +stable test",
            "cargo --locked test",
            "cargo --config 'build.rustflags=[\"--cfg\", \"demo\"]' test --lib",
            "cargo +nightly -Zunstable-options -C 'some path' test",
            "cargo\t+stable\ttest --lib",
            "cargo +stable 'te'\"st\" --lib",
            "RUSTUP_TOOLCHAIN=nightly cargo +stable test",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(command, &["cargo test".to_string()]),
                None,
                "{command}"
            );
        }
        for command in ["cargo +stable check", "cargo --config test check"] {
            assert_eq!(
                rewrite_command_no_prefixes(command, &["cargo test".to_string()]),
                Some(format!("rtk {command}")),
                "{command}"
            );
        }
        assert_eq!(
            rewrite_command_no_prefixes("cargo +stable test", &["cargo +stable test".to_string()]),
            None
        );
    }

    #[test]
    fn test_exclude_cargo_arguments_keep_their_raw_spelling() {
        for (pattern, command, excluded) in [
            ("^cargo test$", "cargo +stable test", true),
            ("^cargo test$", "cargo +stable test --lib", false),
            ("cargo test --lib", "cargo --locked test --lib", true),
            ("cargo test --lib", "cargo --locked test --bins", false),
            ("^cargo test  --lib$", "cargo +stable test  --lib", true),
            (
                "^cargo test --package 'some package'$",
                "cargo --locked test --package 'some package'",
                true,
            ),
            (
                "^cargo test --package 'some package'$",
                "cargo --locked test --package \"some package\"",
                false,
            ),
            (
                "^cargo test$",
                "cargo +nightly -Zunstable-options -C 'some path' test",
                true,
            ),
        ] {
            let expected = (!excluded).then(|| format!("rtk {command}"));
            assert_eq!(
                rewrite_command_no_prefixes(command, &[pattern.to_string()]),
                expected,
                "{pattern}: {command}"
            );
        }
    }

    #[test]
    fn test_exclude_regex_pattern() {
        let excluded = vec!["^curl".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("curl http://example.com", &excluded),
            None
        );
    }

    #[test]
    fn test_exclude_invalid_regex_fallback() {
        let excluded = vec!["curl[".to_string()];
        assert!(rewrite_command_no_prefixes("curl http://example.com", &excluded).is_some());
    }

    #[test]
    fn test_exclude_covers_php_wrapper_forms() {
        // The rewrite path normalizes `php` + ini flags, `./`, and vendor/composer
        // bin dirs; the exclusion must see the same canonical form.
        for (pattern, cmd) in [
            ("phpunit", "vendor/bin/phpunit tests/"),
            ("phpunit", "php vendor/bin/phpunit tests/"),
            ("phpunit", "php bin/phpunit"),
            ("phpstan", "php vendor/bin/phpstan analyse src"),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[pattern.to_string()]),
                None,
                "expected `{}` to be excluded by `{}`",
                cmd,
                pattern
            );
        }
        // A different PHP tool is untouched.
        assert!(
            rewrite_command_no_prefixes(
                "php vendor/bin/phpstan analyse src",
                &["phpunit".to_string()]
            )
            .is_some()
        );
    }

    #[test]
    fn test_exclude_matches_wrapper_invoked_form() {
        // #243: the README example, across every form that reaches `rtk playwright`.
        let excluded = vec!["playwright".to_string()];
        for cmd in [
            "playwright test",
            "npx playwright test",
            "pnpm exec playwright test",
            "pnpm dlx playwright test",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &excluded),
                None,
                "expected `{}` to be excluded",
                cmd
            );
        }
    }

    #[test]
    fn test_exclude_covers_interpreter_and_path_forms() {
        // #3035: the interpreter form, and the path forms noted in #1053.
        for (pattern, cmd) in [
            ("pytest", "python3 -m pytest tests/ -q"),
            ("pytest", "python -m pytest tests/"),
            ("mypy", "python -m mypy ."),
            ("gradlew", "./gradlew assembleDebug"),
            ("phpunit", "vendor/bin/phpunit tests/"),
            ("rspec", "bundle exec rspec"),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[pattern.to_string()]),
                None,
                "expected `{}` to be excluded by `{}`",
                cmd,
                pattern
            );
        }
    }

    #[test]
    fn test_exclude_covers_wrapper_when_tool_name_differs_from_target() {
        // `eslint` and `biome` both resolve to `rtk lint`, so matching the resolved
        // target instead of the peeled command would miss the wrapper form entirely.
        let excluded = vec!["eslint".to_string()];
        assert_eq!(rewrite_command_no_prefixes("eslint .", &excluded), None);
        assert_eq!(rewrite_command_no_prefixes("npx eslint .", &excluded), None);
        // ...and does not reach the other tool sharing that target.
        assert!(rewrite_command_no_prefixes("npx biome check .", &excluded).is_some());
    }

    #[test]
    fn test_exclude_keeps_arguments_so_anchored_regex_still_narrows() {
        // An end-anchored entry exists to exclude the bare invocation only. Peeling
        // must not drop the arguments, or `^ls$` would swallow every `ls`.
        let excluded = vec!["^ls$".to_string()];
        assert_eq!(rewrite_command_no_prefixes("ls", &excluded), None);
        assert!(rewrite_command_no_prefixes("ls -la", &excluded).is_some());

        // The same anchoring works through a wrapper.
        let excluded = vec!["^pytest ".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("python3 -m pytest tests/", &excluded),
            None
        );
    }

    #[test]
    fn test_exclude_does_not_widen_across_tools_sharing_a_target() {
        // Entries name the tool the user types, not rtk's internal command, so an
        // entry must not leak to every tool routed to the same filter.
        for (pattern, cmd) in [
            ("read", "cat foo.txt"),
            ("lint", "eslint ."),
            ("lint", "biome check ."),
            ("git", "yadm status"),
        ] {
            assert!(
                rewrite_command_no_prefixes(cmd, &[pattern.to_string()]).is_some(),
                "`{}` must not be excluded by `{}`",
                cmd,
                pattern
            );
        }
    }

    #[test]
    fn test_exclude_peeled_form_is_exact_token() {
        let excluded = vec!["go".to_string()];
        assert!(rewrite_command_no_prefixes("golangci-lint run ./...", &excluded).is_some());
        assert_eq!(
            rewrite_command_no_prefixes("go build ./...", &excluded),
            None
        );
        // A rule whose prefix carries a subcommand keeps it, so `golangci-lint run`
        // does not collapse to `run`.
        assert_eq!(
            rewrite_command_no_prefixes("golangci-lint run ./...", &["golangci-lint".to_string()]),
            None
        );
    }

    #[test]
    fn test_exclude_subcommand_pattern_stays_narrow() {
        let excluded = vec!["git push".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("git push origin main", &excluded),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("git status", &excluded),
            Some("rtk git status".into())
        );
    }

    #[test]
    fn test_exclude_does_not_substring_match() {
        let excluded = vec!["go".to_string()];
        assert!(rewrite_command_no_prefixes("golangci-lint run ./...", &excluded).is_some());
    }

    #[test]
    fn test_exclude_does_not_match_hyphenated_command() {
        let excluded = vec!["golangci".to_string()];
        assert!(rewrite_command_no_prefixes("golangci-lint run ./...", &excluded).is_some());
    }

    #[test]
    fn test_exclude_empty_pattern_ignored() {
        let excluded = vec!["".to_string()];
        assert!(rewrite_command_no_prefixes("git status", &excluded).is_some());
    }

    #[test]
    fn test_exclude_bare_anchor_ignored() {
        let excluded = vec!["^".to_string()];
        assert!(rewrite_command_no_prefixes("git status", &excluded).is_some());
    }

    /// A rule matches against a whole command line, so a pattern that ends in
    /// a bare alternation matches any command whose subcommand merely *starts*
    /// with a listed one — `git branchless` routes into `rtk git` (#4009).
    #[test]
    fn test_every_rule_pattern_is_anchored_at_both_ends() {
        // The spellings in use. `[ \t\n]+` is the form used by rules that take
        // a whole command rather than a subcommand alternation. `\b`, `\s` and
        // `\S` are not among them: they end a word at `\r`, a vertical tab, a
        // form feed or a non-breaking space (and `\b` at any punctuation), where
        // bash keeps reading it.
        const APPROVED_SUFFIXES: &[&str] = &[
            r"(?:[ \t\n]|$|[;|&()<>])",
            // `:` ends the word too where a namespaced subcommand is the point:
            // `rake test:unit` and `rails test:system` are the task, not a
            // command that merely starts with `test`.
            r"(?:[ \t\n:]|$|[;|&()<>])",
            r#"(?:[ \t\n"']|$)"#,
            r"(?:[ \t\n]|$)",
            r"([ \t\n]|$)",
            r"[ \t\n]+",
            r"$",
        ];

        // Pending #3676, which is what would give pnpm's bare script forms a
        // terminator. An entry that no longer matches any rule fails the check
        // below, so this cannot rot into a permanent exemption.
        const PENDING: &[&str] =
            &[r"^pnpm[ \t\n]+(exec|i|install|list|ls|outdated|run|run-script)"];

        let mut unanchored_start = Vec::new();
        let mut unicode_word_end = Vec::new();
        let mut unterminated = Vec::new();
        for rule in RULES {
            if !rule.pattern.starts_with('^') {
                unanchored_start.push(rule.pattern);
            }
            if [r"\b", r"\s", r"\S"]
                .iter()
                .any(|escape| rule.pattern.contains(escape))
            {
                unicode_word_end.push(rule.pattern);
            }
            if PENDING.contains(&rule.pattern) {
                continue;
            }
            if !APPROVED_SUFFIXES.iter().any(|s| rule.pattern.ends_with(s)) {
                unterminated.push(rule.pattern);
            }
        }

        assert!(
            unanchored_start.is_empty(),
            "patterns match against a whole command line, so one that does not \
             start with `^` fires on a path component or a wrapper argument: \
             {unanchored_start:#?}"
        );
        assert!(
            unicode_word_end.is_empty(),
            "`\\b`, `\\s` and `\\S` end a word at `\\r`, a vertical tab, a form \
             feed or a non-breaking space, which bash reads as word bytes; spell \
             a separator `[ \\t\\n]` and end the word with \
             `(?:[ \\t\\n]|$|[;|&()<>])` instead: {unicode_word_end:#?}"
        );
        assert!(
            unterminated.is_empty(),
            "these patterns do not end at a word boundary, so any command whose \
             subcommand merely starts with a listed one is rewritten (#4009): \
             {unterminated:#?}"
        );

        let stale: Vec<&str> = PENDING
            .iter()
            .copied()
            .filter(|p| !RULES.iter().any(|r| r.pattern == *p))
            .collect();
        assert!(
            stale.is_empty(),
            "PENDING names patterns no longer in RULES — drop them rather than \
             leave a standing exemption: {stale:#?}"
        );
    }

    /// A classification names the rule that matched, the last of the rules that do, and
    /// the rewrite acts on that rule: of the two rules that route to `rtk uv` or `rtk php`,
    /// each command is matched by its own, and a command several rules match is the last's.
    #[test]
    fn test_the_classification_names_the_rule_that_matched() {
        let rule_of_command = |command: &str| match classify_command(command) {
            Classification::Supported {
                rule,
                rtk_equivalent,
                category,
                ..
            } => {
                assert_eq!(RULES[rule].rtk_cmd, rtk_equivalent, "{command}");
                assert_eq!(RULES[rule].category, category, "{command}");
                assert!(COMPILED[rule].is_match(command), "{command}");
                rule
            }
            other => panic!("{command}: {other:?}"),
        };
        let (run, sync) = (rule_of_command("uv run pytest"), rule_of_command("uv sync"));
        assert_ne!(run, sync);
        assert_eq!(RULES[run].rtk_cmd, RULES[sync].rtk_cmd);
        let (artisan, lint) = (
            rule_of_command("php artisan migrate"),
            rule_of_command("php -l x.php"),
        );
        assert_ne!(artisan, lint);
        assert_eq!(RULES[artisan].rtk_cmd, RULES[lint].rtk_cmd);
        // `pnpm exec vitest` matches the `pnpm` rule and the `vitest` rule, which comes later.
        let vitest = rule_of_command("pnpm exec vitest");
        assert_eq!(RULES[vitest].rtk_cmd, "rtk vitest");
        let matching: Vec<usize> = REGEX_SET.matches("pnpm exec vitest").into_iter().collect();
        assert!(matching.len() > 1);
        assert_eq!(matching.last(), Some(&vitest));
    }

    /// The index of the one rule that routes to `rtk_cmd`.
    fn rule_of(rtk_cmd: &str) -> usize {
        let mut routed = RULES
            .iter()
            .enumerate()
            .filter(|(_, rule)| rule.rtk_cmd == rtk_cmd);
        let (index, _) = routed.next().expect("a rule routes to the command");
        assert!(routed.next().is_none(), "{rtk_cmd} is several rules");
        index
    }

    #[test]
    fn test_all_patterns_are_valid_regex() {
        use regex::Regex;
        for (i, rule) in RULES.iter().enumerate() {
            assert!(
                Regex::new(rule.pattern).is_ok(),
                "RULES[{i}] ({}) has invalid pattern '{}'",
                rule.rtk_cmd,
                rule.pattern
            );
        }
    }

    // --- #196: gh --json/--jq/--template passthrough ---

    #[test]
    fn test_rewrite_gh_json_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("gh pr list --json number,title", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_gh_jq_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("gh pr list --json number --jq '.[].number'", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_gh_template_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("gh pr view 42 --template '{{.title}}'", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_gh_api_json_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("gh api repos/owner/repo --jq '.name'", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_gh_without_json_still_works() {
        assert_eq!(
            rewrite_command_no_prefixes("gh pr list", &[]),
            Some("rtk gh pr list".into())
        );
    }

    // --- #508: RTK_DISABLED detection helpers ---

    #[test]
    fn test_cmd_has_rtk_disabled_prefix() {
        assert!(cmd_has_rtk_disabled_prefix("RTK_DISABLED=1 git status"));
        assert!(cmd_has_rtk_disabled_prefix(
            "FOO=1 RTK_DISABLED=1 cargo test"
        ));
        assert!(cmd_has_rtk_disabled_prefix(
            "RTK_DISABLED=true git log --oneline"
        ));
        assert!(cmd_has_rtk_disabled_prefix(
            "'env' RTK_DISABLED=1 git status"
        ));
        // `gain`'s warning has no coverage gate, so this predicate stays purely
        // syntactic (`split_env_prefix`): a `sudo`-first bypass is not counted there.
        // The wrapper-aware peel is discover-only, where the gate can judge it.
        assert!(!cmd_has_rtk_disabled_prefix(
            "sudo RTK_DISABLED=1 docker ps"
        ));
        assert!(!cmd_has_rtk_disabled_prefix(
            "sudo -E RTK_DISABLED=1 docker ps"
        ));
        assert!(cmd_has_rtk_disabled_prefix("RTK_DISABLED=1 sudo docker ps"));
        assert!(cmd_has_rtk_disabled_prefix(
            "RTK_DISABLED=1 sudo -E docker ps"
        ));
        assert!(!cmd_has_rtk_disabled_prefix("git status"));
        assert!(!cmd_has_rtk_disabled_prefix("rtk git status"));
        assert!(!cmd_has_rtk_disabled_prefix("SOME_VAR=1 git status"));
        assert!(!cmd_has_rtk_disabled_prefix("sudo docker ps"));

        // Leading RTK_DISABLED= still reports true via split_env_prefix
        // fallthrough when the command word is unsupported (pre-existing gain
        // behavior). Discover only counts Supported actual commands, so this
        // does not create a false bypass example — see analytics strip tests
        // for the "do not peel into docker/git" guarantee.
        assert!(cmd_has_rtk_disabled_prefix(
            "RTK_DISABLED=1 ssh host docker ps"
        ));

        // sudo-wrapped disabled + unsupported command word: rewrite helper does
        // not strip sudo, so this is not a detected bypass prefix.
        assert!(!cmd_has_rtk_disabled_prefix(
            "sudo -E RTK_DISABLED=1 ./deploy.sh docker ps"
        ));

        // KuSh #3808: sudo -flag must not make later -e RTK_DISABLED= a prefix.
        assert!(!cmd_has_rtk_disabled_prefix(
            "sudo -E docker run -e RTK_DISABLED=1 myimage npm run build"
        ));
        assert!(!cmd_has_rtk_disabled_prefix(
            "sudo docker run -e RTK_DISABLED=1 myimage npm run build"
        ));

        // KuSh #3808: do not look past && (gain passes unsplit lines).
        assert!(!cmd_has_rtk_disabled_prefix(
            "sudo -E ls && docker run -e RTK_DISABLED=1 img git status"
        ));

        // Shallow parse: value-taking sudo flags (`-u root`) are not a prefix.
        assert!(!cmd_has_rtk_disabled_prefix(
            "sudo -E -u root RTK_DISABLED=1 docker ps"
        ));
    }

    /// The variable is an assignment word of the prefix, not text anywhere in it: a quoted
    /// value that mentions it, or a name that merely ends with it, disables nothing.
    #[test]
    fn test_prefix_contains_rtk_disabled_reads_words() {
        for prefix in [
            "env RTK_DISABLED=1 ",
            "FOO='a b' RTK_DISABLED=1 ",
            "FOO=1 RTK_DISABLED=1 ",
            "RTK_DISABLED+=1 ",
            "RTK_DISABLED= ",
            "RTK_DISABLED='1 2' ",
            "RTK_DISABLED=1 ",
            "RTK_DISABLED=1\\ 2 ",
        ] {
            assert!(prefix_contains_rtk_disabled(prefix), "{prefix:?}");
        }
        for prefix in [
            "",
            "\"RTK_DISABLED=1\" ",
            r#"MSG="use RTK_DISABLED=1" FOO=1 "#,
            "MSG='use RTK_DISABLED=1'",
            "MSG='use RTK_DISABLED=1' ",
            "MSG=use\\ RTK_DISABLED=1 ",
            "NOT_RTK_DISABLED=1 ",
        ] {
            assert!(!prefix_contains_rtk_disabled(prefix), "{prefix:?}");
        }
    }

    /// `rtk gain`'s reader and the rewrite's walk (which `rtk discover` asks) see a message
    /// that only mentions the variable as data.
    #[test]
    fn test_quoted_rtk_disabled_data_is_not_a_bypass() {
        let message = "MSG='use RTK_DISABLED=1' git status";

        assert!(!cmd_has_rtk_disabled_prefix(message));
        assert!(!words_set_rtk_disabled(&words(message, &tokenize(message))));
        assert!(cmd_has_rtk_disabled_prefix(
            "MSG='use RTK_DISABLED=1' RTK_DISABLED=1 git status"
        ));
    }

    /// The readers of a quoted shell wrapper (what a rewrite reaches, what the permission gate
    /// checks) look past an assignment that only mentions the variable.
    #[test]
    fn test_quoted_rtk_disabled_data_does_not_hide_a_shell_wrapper() {
        assert_eq!(
            rewrite_command_no_prefixes(r#"bash -c "MSG='use RTK_DISABLED=1'; git status""#, &[]),
            Some(r#"bash -c "MSG='use RTK_DISABLED=1'; rtk git status""#.into())
        );

        // A routable wrapper around such a script is still routed whole.
        assert_eq!(
            rewrite_command_no_prefixes(
                r#"uv run bash -c 'MSG="use RTK_DISABLED=1"; echo hi'"#,
                &[]
            ),
            Some(r#"rtk uv run bash -c 'MSG="use RTK_DISABLED=1"; echo hi'"#.into())
        );

        let segment = "MSG='use RTK_DISABLED=1' bash -c 'git status'";
        assert_eq!(
            shell_wrapper_positions(segment, &[]),
            vec![segment, "bash -c 'git status'"]
        );
    }

    #[test]
    fn test_split_env_prefix_keeps_the_bypass_visible() {
        assert_eq!(
            split_env_prefix("RTK_DISABLED=1 git status"),
            ("RTK_DISABLED=1 ", "git status")
        );
        assert_eq!(
            split_env_prefix("FOO=1 RTK_DISABLED=1 cargo test"),
            ("FOO=1 RTK_DISABLED=1 ", "cargo test")
        );
        assert_eq!(split_env_prefix("git status"), ("", "git status"));
        // Rewrite helper still does not strip sudo (see `split_env_prefix` / #146).
        assert_eq!(
            split_env_prefix("sudo RTK_DISABLED=1 docker ps"),
            ("", "sudo RTK_DISABLED=1 docker ps")
        );
    }

    /// An assignment with no command after it is a statement of its own: the reader of a quoted
    /// script and the splitter agree with `rtk rewrite` that it disables nothing. (`rtk gain`
    /// and `rtk discover` are covered by their own tests.)
    #[test]
    fn test_a_bare_rtk_disabled_statement_opts_nothing_out() {
        assert_eq!(
            rewrite_command_no_prefixes("uv run bash -c 'RTK_DISABLED=1; echo hi'", &[]),
            Some("rtk uv run bash -c 'RTK_DISABLED=1; echo hi'".into())
        );
        assert_eq!(
            shell_wrapper_positions("RTK_DISABLED=1", &[]),
            vec!["RTK_DISABLED=1"]
        );
        assert_eq!(split_env_prefix("RTK_DISABLED=1"), ("RTK_DISABLED=1", ""));
    }

    /// Arrays and parameter expansions are one word as `read_grammar` reads them. Command
    /// substitutions and backticks can hold commands whose word ends the rewrite cannot attest.
    #[test]
    fn test_the_rewrite_leaves_an_array_or_expansion_value_alone() {
        for cmd in ["a+=(git diff --stat)", "a=(git diff --stat)"] {
            assert_eq!(split_env_prefix(cmd), (cmd, ""), "{cmd}");
            assert_eq!(rewrite_command_no_prefixes(cmd, &[]), None, "{cmd}");
        }
        for cmd in [
            "X=$(git diff --stat) git status",
            "X=`git diff --stat` git status",
            "x=$(git diff --stat) git status",
            "x=`git diff --stat`",
        ] {
            assert_eq!(split_env_prefix(cmd), ("", cmd), "{cmd}");
            assert_eq!(rewrite_command_no_prefixes(cmd, &[]), None, "{cmd}");
        }
        let statement = "x=${y:-git diff x}";
        assert_eq!(split_env_prefix(statement), (statement, ""));
        assert_eq!(rewrite_command_no_prefixes(statement, &[]), None);
        let parameter = "A=${X:- git status x } printenv A";
        assert_eq!(
            split_env_prefix(parameter),
            ("A=${X:- git status x } ", "printenv A")
        );
        assert_eq!(rewrite_command_no_prefixes(parameter, &[]), None);
        for (cmd, rewritten) in [
            (
                "a=$(case x in a) git status;; esac) git diff",
                "a=$(case x in a) git status;; esac) rtk git diff",
            ),
            ("a=${X} git status", "a=${X} rtk git status"),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                Some(rewritten.into()),
                "{cmd}"
            );
        }
        assert_eq!(
            rewrite_command_no_prefixes("cmd=(git diff --stat); \"${cmd[@]}\"", &[]),
            None
        );
    }

    /// For the names the pattern this replaced knew, a value the scan cannot read is read as that
    /// pattern read it, at the first blank: a line it rewrote is still rewritten, and an
    /// `RTK_DISABLED=` after such a value still disables the rewrite. An escaped or doubled `$`
    /// opens nothing, so the `{` after it is an ordinary character and the value ends at its
    /// blank.
    #[test]
    fn test_an_unreadable_value_is_read_as_before_for_an_uppercase_name() {
        for (cmd, rewritten) in [
            ("A=$${ git status", "A=$${ rtk git status"),
            ("A=${X:-d} git status", "A=${X:-d} rtk git status"),
            ("A=\\${ git status", "A=\\${ rtk git status"),
            (
                "FLAGS=${FLAGS:-\"-v\"} cargo test",
                "FLAGS=${FLAGS:-\"-v\"} rtk cargo test",
            ),
            (
                "GIT_DIR=${PWD}/.git git log",
                "GIT_DIR=${PWD}/.git rtk git log",
            ),
            (
                "OUT=${OUT:-$PWD/out} cargo test",
                "OUT=${OUT:-$PWD/out} rtk cargo test",
            ),
            (
                "RUST_LOG=${LEVEL} cargo test",
                "RUST_LOG=${LEVEL} rtk cargo test",
            ),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                Some(rewritten.into()),
                "{cmd}"
            );
        }
        assert!(matches!(
            classify_command("FOO=${X} git status"),
            Classification::Supported { .. }
        ));
        for cmd in [
            "A=${arr[0]} RTK_DISABLED=1 git status",
            "RTK_DISABLED=1 A=${X:-$Y} git status",
        ] {
            assert_eq!(rewrite_command_no_prefixes(cmd, &[]), None, "{cmd}");
        }
    }

    /// `gain` reads a whole line, command by command, as the rewrite does: an assignment with no
    /// command behind it disables nothing, a newline ends an assignment as a blank does, and an
    /// `RTK_DISABLED=` counts wherever its command sits in the line.
    #[test]
    fn test_gain_reads_each_command_of_a_line() {
        for (cmd, disabled) in [
            ("A=${arr[0]} RTK_DISABLED=1 git status", true),
            ("A=1;RTK_DISABLED=1 git status", true),
            ("echo hi && RTK_DISABLED=1 git status", true),
            ("FOO=1 RTK_DISABLED=1", false),
            ("RTK_DISABLED=1", false),
            ("RTK_DISABLED=1 && git status", false),
            ("RTK_DISABLED=1 A=${X:-$Y} git status", true),
            ("RTK_DISABLED=1 git status", true),
            ("RTK_DISABLED=1; git status", false),
            ("X=1\nRTK_DISABLED=1 git status", true),
        ] {
            assert_eq!(cmd_has_rtk_disabled_prefix(cmd), disabled, "{cmd:?}");
        }
    }

    /// A newline ends an assignment as a blank does, so the command on the next line is the
    /// command: a line that holds a heredoc or `$((` reaches this splitter whole.
    #[test]
    fn test_env_prefix_ends_at_a_newline() {
        assert_eq!(
            split_env_prefix("FOO=1\ngit status"),
            ("FOO=1\n", "git status")
        );
        assert_eq!(
            split_env_prefix("A=1 B=2\r\ngit status"),
            ("A=1 B=2\r\n", "git status")
        );
    }

    /// An ANSI-C-quoted value is one word through its closing quote, so the command after it
    /// remains separate.
    #[test]
    fn test_env_prefix_ends_a_value_at_the_closing_ansi_c_quote() {
        for (cmd, prefix, rest) in [
            ("D=$'a\\'b' git status", "D=$'a\\'b' ", "git status"),
            ("D=$'a\\'b' E=1 git status", "D=$'a\\'b' E=1 ", "git status"),
            ("env D=$'a\\'b' git status", "env D=$'a\\'b' ", "git status"),
            ("D=$'a\\'b'", "D=$'a\\'b'", ""),
            ("D=1", "D=1", ""),
        ] {
            assert_eq!(split_env_prefix(cmd), (prefix, rest), "{cmd:?}");
        }
        // What a rule may name: the command behind each prefix, peeled in turn.
        for (cmd, behind) in [
            ("D=$'a\\'b' git status", "git status"),
            ("env D=$'a\\'b' git status", "git status"),
        ] {
            let found = matching_readings(cmd);
            assert!(
                found.complete && found.readings.contains(&behind),
                "{cmd:?}"
            );
        }
        let alone = "D=$'a\\'b'";
        assert_eq!(matching_readings(alone).readings, vec![alone]);
    }

    /// A quoted value is one word however many blanks it holds. Reading it with
    /// a pattern let the value alternation backtrack into the quotes whenever
    /// the quoted form was not followed by a blank — at the end of a line, or
    /// before a `;` — so `D='# shellcheck disable=SC2034'` was read as the
    /// assignment `D='# ` and a command `shellcheck`, and the rewrite edited
    /// inside the literal (#3262).
    #[test]
    fn test_a_quoted_value_is_one_word() {
        for (cmd, prefix, rest) in [
            // A quoted value stays one word whether or not a command follows it.
            (
                "D='# shellcheck disable=SC2034'",
                "D='# shellcheck disable=SC2034'",
                "",
            ),
            ("D=\"x y\"", "D=\"x y\"", ""),
            ("D='no trailing space'", "D='no trailing space'", ""),
            // And the forms that always worked, which must keep working.
            ("FOO=bar git status", "FOO=bar ", "git status"),
            (
                "GIT_SSH_COMMAND='ssh -o X=no' git push",
                "GIT_SSH_COMMAND='ssh -o X=no' ",
                "git push",
            ),
            ("env FOO=1 cargo test", "env FOO=1 ", "cargo test"),
            ("FOO=a\\ b git status", "FOO=a\\ b ", "git status"),
            // A backslash escapes inside double quotes, not inside single ones.
            (
                "FOO=\"he said \\\"hi\\\"\" git status",
                "FOO=\"he said \\\"hi\\\"\" ",
                "git status",
            ),
            // An assignment is bash's: any case, `+=`, and a quoted value
            // that ends the line is still one word.
            ("foo=bar git status", "foo=bar ", "git status"),
            ("Foo_1=bar git status", "Foo_1=bar ", "git status"),
            ("_x=1 git status", "_x=1 ", "git status"),
            ("foo+=x git status", "foo+=x ", "git status"),
            ("a=1 B=2 git status", "a=1 B=2 ", "git status"),
            ("env foo=1 cargo test", "env foo=1 ", "cargo test"),
            (
                "d='# shellcheck disable=SC2034'",
                "d='# shellcheck disable=SC2034'",
                "",
            ),
            // And what bash runs as a command rather than assigning.
            ("1a=b git status", "", "1a=b git status"),
            ("=x git status", "", "=x git status"),
            ("foo-bar=x git status", "", "foo-bar=x git status"),
            ("\"foo\"=x git status", "", "\"foo\"=x git status"),
            // A word of nothing but escapes ends the prefix like any other word
            // that is not an assignment. Lose it and the assignment behind it is
            // swallowed too, and `BAZ=1` stops being the env var it is.
            (
                "FOO=bar \\' BAZ=1 git status",
                "FOO=bar ",
                "\\' BAZ=1 git status",
            ),
            // `sudo` is never stripped (#146).
            ("sudo docker ps", "", "sudo docker ps"),
            // `env` runs under any spelling bash reads as `env`, as the walk
            // reads it; a quoted assignment, or a word that expands, is a
            // command word.
            ("'env' git status", "'env' ", "git status"),
            ("\\env FOO=1 git status", "\\env FOO=1 ", "git status"),
            ("e\"nv\" git status", "e\"nv\" ", "git status"),
            ("'FOO=1' git status", "", "'FOO=1' git status"),
            ("$E git status", "", "$E git status"),
            // Both halves end where a word does: bare blanks around the line
            // go, an escaped one stays with its word.
            (" \tFOO=1  ls \t", "FOO=1  ", "ls"),
            ("FOO=1 cat f\\ ", "FOO=1 ", "cat f\\ "),
            ("FOO=a\\ ", "FOO=a\\ ", ""),
            (" \t", "", ""),
        ] {
            assert_eq!(split_env_prefix(cmd), (prefix, rest), "{cmd}");
        }
    }

    /// The value belongs to the assignment, so a command inside it is not a
    /// command — but the real one after it still is.
    #[test]
    fn test_a_command_after_a_quoted_assignment_is_still_rewritten() {
        assert_eq!(
            rewrite_command_no_prefixes("D='# shellcheck disable=SC2034'; git status", &[]),
            Some("D='# shellcheck disable=SC2034'; rtk git status".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("D='x shellcheck y'; echo hi", &[]),
            None,
            "nothing here is a command RTK handles"
        );
        // The same holds for a lowercase name, which bash assigns just the same.
        assert_eq!(
            rewrite_command_no_prefixes("d='# shellcheck disable=SC2034'; git status", &[]),
            Some("d='# shellcheck disable=SC2034'; rtk git status".into())
        );
    }

    /// An assignment prefix is bash's, whatever the case of its name: the
    /// command after it is the command, and the assignment is carried over
    /// byte for byte. A word bash runs rather than assigns is left alone.
    #[test]
    fn test_any_assignment_bash_accepts_is_looked_past() {
        for (cmd, expected) in [
            ("foo=bar git status", Some("foo=bar rtk git status")),
            ("foo+=x git status", Some("foo+=x rtk git status")),
            ("a=1 B=2 git status", Some("a=1 B=2 rtk git status")),
            ("foo='a b' git status", Some("foo='a b' rtk git status")),
            ("1a=b git status", None),
            ("foo-bar=x git status", None),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]).as_deref(),
                expected,
                "{cmd}"
            );
        }
    }

    // --- #485: absolute path normalization ---

    #[test]
    fn test_classify_absolute_path_grep() {
        assert_eq!(
            classify_command("/usr/bin/grep -rni pattern"),
            Classification::Supported {
                rule: rule_of("rtk grep"),
                rtk_equivalent: "rtk grep",
                category: "Files",
                estimated_savings_pct: 75.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_absolute_path_ls() {
        assert_eq!(
            classify_command("/bin/ls -la"),
            Classification::Supported {
                rule: rule_of("rtk ls"),
                rtk_equivalent: "rtk ls",
                category: "Files",
                estimated_savings_pct: 65.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_absolute_path_git() {
        assert_eq!(
            classify_command("/usr/local/bin/git status"),
            Classification::Supported {
                rule: rule_of("rtk git"),
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_absolute_path_no_args() {
        // /usr/bin/find alone → still classified
        assert_eq!(
            classify_command("/usr/bin/find ."),
            Classification::Supported {
                rule: rule_of("rtk find"),
                rtk_equivalent: "rtk find",
                category: "Files",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_strip_absolute_path_helper() {
        assert_eq!(strip_absolute_path("/usr/bin/grep -rn foo"), "grep -rn foo");
        assert_eq!(strip_absolute_path("/bin/ls -la"), "ls -la");
        assert_eq!(strip_absolute_path("grep -rn foo"), "grep -rn foo");
        assert_eq!(strip_absolute_path("/usr/local/bin/git"), "git");
    }

    // --- #163: git global options ---

    #[test]
    fn test_classify_git_with_dash_c_path() {
        assert_eq!(
            classify_command("git -C /tmp status"),
            Classification::Supported {
                rule: rule_of("rtk git"),
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_git_no_pager_log() {
        assert_eq!(
            classify_command("git --no-pager log -5"),
            Classification::Supported {
                rule: rule_of("rtk git"),
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_git_git_dir() {
        assert_eq!(
            classify_command("git --git-dir /tmp/.git status"),
            Classification::Supported {
                rule: rule_of("rtk git"),
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_rewrite_git_dash_c() {
        assert_eq!(
            rewrite_command_no_prefixes("git -C /tmp status", &[]),
            Some("rtk git -C /tmp status".to_string())
        );
    }

    #[test]
    fn test_rewrite_git_no_pager() {
        assert_eq!(
            rewrite_command_no_prefixes("git --no-pager log -5", &[]),
            Some("rtk git --no-pager log -5".to_string())
        );
    }

    #[test]
    fn test_strip_git_global_opts_helper() {
        assert_eq!(strip_git_global_opts("git -C /tmp status"), "git status");
        assert_eq!(strip_git_global_opts("git --no-pager log"), "git log");
        assert_eq!(strip_git_global_opts("git status"), "git status");
        assert_eq!(strip_git_global_opts("cargo test"), "cargo test");
    }

    #[test]
    fn test_strip_golangci_global_opts_helper() {
        assert_eq!(
            strip_golangci_global_opts("golangci-lint -v run ./..."),
            "golangci-lint run ./..."
        );
        assert_eq!(
            strip_golangci_global_opts("golangci-lint --color never run ./..."),
            "golangci-lint run ./..."
        );
        assert_eq!(
            strip_golangci_global_opts("golangci-lint --color=never run ./..."),
            "golangci-lint run ./..."
        );
        assert_eq!(
            strip_golangci_global_opts("golangci-lint --config=foo.yml run ./..."),
            "golangci-lint run ./..."
        );
        assert_eq!(
            strip_golangci_global_opts("golangci-lint version"),
            "golangci-lint version"
        );
        assert_eq!(strip_golangci_global_opts("cargo test"), "cargo test");
    }

    // --- #wc: wc filter was silently ignored by the hook ---

    #[test]
    fn test_classify_wc_supported() {
        // BUG: "wc " was in IGNORED_PREFIXES despite wc_cmd.rs having a full filter.
        // This test documents the bug: it must FAIL before the fix and PASS after.
        assert_eq!(
            classify_command("wc -l src/main.rs"),
            Classification::Supported {
                rule: rule_of("rtk wc"),
                rtk_equivalent: "rtk wc",
                category: "Files",
                estimated_savings_pct: 60.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_wc_multi_file() {
        assert_eq!(
            classify_command("wc src/*.rs"),
            Classification::Supported {
                rule: rule_of("rtk wc"),
                rtk_equivalent: "rtk wc",
                category: "Files",
                estimated_savings_pct: 60.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_rewrite_wc() {
        assert_eq!(
            rewrite_command_no_prefixes("wc -l src/main.rs", &[]),
            Some("rtk wc -l src/main.rs".into())
        );
    }

    #[test]
    fn test_rewrite_wc_multi_file() {
        assert_eq!(
            rewrite_command_no_prefixes("wc src/*.rs", &[]),
            Some("rtk wc src/*.rs".into())
        );
    }

    #[test]
    fn test_classify_command_substitution_passthrough() {
        assert_eq!(
            classify_command("git log $(git rev-parse HEAD~1)"),
            Classification::Supported {
                rule: rule_of("rtk git"),
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_rewrite_command_substitution_passthrough() {
        assert_eq!(
            rewrite_command_no_prefixes("git log $(git rev-parse HEAD~1)", &[]),
            Some("rtk git log $(git rev-parse HEAD~1)".into())
        );
    }

    #[test]
    fn test_split_command_substitution_no_split() {
        assert_eq!(
            split_command_chain("git log $(git rev-parse HEAD~1)"),
            vec!["git log $(git rev-parse HEAD~1)"]
        );
    }

    #[test]
    fn test_shell_prefix_noglob() {
        assert_eq!(
            rewrite_command_no_prefixes("noglob git status", &[]),
            Some("noglob rtk git status".into())
        );
    }

    #[test]
    fn test_shell_prefix_command() {
        assert_eq!(
            rewrite_command_no_prefixes("command git status", &[]),
            Some("command rtk git status".into())
        );
    }

    #[test]
    fn test_shell_prefix_builtin_exec_nocorrect() {
        assert_eq!(
            rewrite_command_no_prefixes("builtin git status", &[]),
            Some("builtin rtk git status".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("exec git status", &[]),
            Some("exec rtk git status".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("nocorrect git status", &[]),
            Some("nocorrect rtk git status".into())
        );
    }

    #[test]
    fn test_shell_prefix_unknown_inner() {
        assert_eq!(
            rewrite_command_no_prefixes("noglob unknown_cmd --flag", &[]),
            None
        );
    }

    // --- transparent_prefixes tests ---

    #[test]
    fn test_transparent_prefix_strips_and_reprepends() {
        let prefixes = vec!["shadowenv exec --".to_string()];
        assert_eq!(
            super::rewrite_command("shadowenv exec -- git status", &[], &prefixes),
            Some("shadowenv exec -- rtk git status".into())
        );
    }

    #[test]
    fn test_transparent_prefix_with_test_runner() {
        let prefixes = vec!["shadowenv exec --".to_string()];
        assert_eq!(
            super::rewrite_command("shadowenv exec -- cargo test", &[], &prefixes),
            Some("shadowenv exec -- rtk cargo test".into())
        );
    }

    #[test]
    fn test_transparent_prefix_unknown_inner_returns_none() {
        let prefixes = vec!["shadowenv exec --".to_string()];
        assert_eq!(
            super::rewrite_command("shadowenv exec -- htop", &[], &prefixes),
            None
        );
    }

    #[test]
    fn test_transparent_prefix_not_matched_is_passthrough() {
        // Without the prefix configured, the wrapper breaks routing.
        assert_eq!(
            super::rewrite_command("shadowenv exec -- git status", &[], &[]),
            None
        );
    }

    #[test]
    fn test_transparent_prefix_composed_with_builtin() {
        // `noglob shadowenv exec -- git status` — builtin layer strips noglob,
        // user layer strips shadowenv exec --, inner `git status` routes.
        let prefixes = vec!["shadowenv exec --".to_string()];
        assert_eq!(
            super::rewrite_command("noglob shadowenv exec -- git status", &[], &prefixes),
            Some("noglob shadowenv exec -- rtk git status".into())
        );
    }

    #[test]
    fn test_transparent_prefix_composed_with_env_prefix() {
        let prefixes = vec!["bundle exec".to_string()];
        assert_eq!(
            super::rewrite_command("RAILS_ENV=test bundle exec git status", &[], &prefixes),
            Some("RAILS_ENV=test bundle exec rtk git status".into())
        );
    }

    /// A prefix that does not lex into whole words (a quote left open, a
    /// trailing backslash) is refused where the configuration is read, so it
    /// matches nothing and the line is left as written.
    #[test]
    fn test_a_prefix_that_does_not_lex_into_whole_words_is_refused() {
        for (prefix, cmd) in [
            ("x 'a", "x 'a ls -la & "),
            ("sh -c \"", "sh -c \" git status\t"),
            ("sh -c \"", "sh -c \" timeout 5 git status"),
            ("x\\", "x\\ git status"),
        ] {
            assert_eq!(
                super::rewrite_command(cmd, &[], &[prefix.to_string()]),
                None,
                "{cmd:?}"
            );
        }
        // The other entries are kept.
        assert_eq!(
            super::rewrite_command(
                "docker exec c git status",
                &[],
                &["x 'a".to_string(), "docker exec c".to_string()]
            ),
            Some("docker exec c rtk git status".to_string())
        );
        // A line that begins with a refused prefix is read as itself: here a
        // quoted shell wrapper, rewritten inside its quotes.
        assert_eq!(
            super::rewrite_command("sh -c \" git status\"", &[], &["sh -c \"".to_string()]),
            Some("sh -c \" rtk git status\"".to_string())
        );
    }

    #[test]
    fn test_env_prefix_composed_with_builtin() {
        assert_eq!(
            rewrite_command_no_prefixes("FOO=bar noglob git status", &[]),
            Some("FOO=bar noglob rtk git status".into())
        );
    }

    /// #2768's fall-through retries a user's own `transparent_prefixes` against
    /// the built-in wrapper's text, not just the plain decision: a user prefix
    /// that starts with a routable wrapper's words (`"uv run --frozen"` starts
    /// with `"uv run"`) only matches on that second reading, because the first
    /// peels `"uv run"` alone and leaves `"--frozen …"`, which nothing matches.
    #[test]
    fn test_routable_fallback_retries_a_user_prefix_not_just_the_decision() {
        let prefixes = vec!["uv run --frozen".to_string()];
        assert_eq!(
            super::rewrite_command("uv run --frozen git status", &[], &prefixes),
            Some("uv run --frozen rtk git status".into())
        );
        assert_eq!(
            super::rewrite_command("uv run --frozen pytest", &[], &prefixes),
            Some("uv run --frozen rtk pytest".into())
        );
        // No filter for the inner command either way: no rewrite, and not
        // `rtk uv run --frozen python x.py` either.
        assert_eq!(
            super::rewrite_command("uv run --frozen python x.py", &[], &prefixes),
            None
        );
    }

    /// A retry's own walk can turn up another routable layer: here the user
    /// prefix `"uv run --frozen"` peels alone and leaves a built-in `"uv run"`
    /// whose inner command nothing rewrites either. That layer gets the same
    /// retry, so the search goes on into a retry's own layers.
    #[test]
    fn test_fallback_search_continues_into_a_fallback_walks_own_layers() {
        let prefixes = vec!["uv run --frozen".to_string()];
        for (input, expected) in [
            (
                "uv run --frozen uv run foo",
                "uv run --frozen rtk uv run foo",
            ),
            (
                "uv run --frozen uv run xyz --flag",
                "uv run --frozen rtk uv run xyz --flag",
            ),
            (
                "uv run --frozen uv run python x.py",
                "uv run --frozen rtk uv run python x.py",
            ),
            (
                "uv run --frozen noglob uv run foo",
                "uv run --frozen noglob rtk uv run foo",
            ),
            (
                "uv run --frozen timeout 5 uv run foo",
                "uv run --frozen timeout 5 rtk uv run foo",
            ),
        ] {
            assert_eq!(
                super::rewrite_command(input, &[], &prefixes),
                Some(expected.into()),
                "{input:?}"
            );
        }
        // Without the user prefix, only the built-in `uv run` falls through,
        // at the front of the line.
        assert_eq!(
            super::rewrite_command("uv run uv run foo", &[], &[]),
            Some("uv run rtk uv run foo".into())
        );
    }

    /// A retry starts at the depth its layer was peeled at, so a nested
    /// fall-through shares the segment's [`MAX_PREFIX_DEPTH`] budget rather
    /// than getting a fresh one.
    #[test]
    fn test_nested_fallback_keeps_the_originating_layers_own_depth_budget() {
        let prefixes = vec![
            "docker exec c".to_string(),
            "uv run --frozen".to_string(),
            "sudo -u bob".to_string(),
            "timeout 5".to_string(),
            "poetry run".to_string(),
        ];
        let excluded = vec!["pytest".to_string()];
        assert_eq!(
            super::rewrite_command(
                "noglob noglob noglob uv run --frozen noglob uv run --frozen noglob noglob noglob noglob git status",
                &excluded,
                &prefixes
            ),
            None
        );
    }

    /// A chain of routable wrappers that a user prefix also matches at every
    /// position gives every layer two readings. Skipping a (position, depth)
    /// pair already tried keeps the search linear in the chain's depth: the
    /// calls are counted, since a timeout could only gesture at that.
    #[test]
    fn test_a_deep_all_routable_chain_stays_bounded() {
        let prefixes = vec!["uv run".to_string()];
        let chain = "uv run ".repeat(20) + "xyz";
        let line = CompoundLex::new(&chain);
        let segment = line.whole().expect("a command");
        let outcome = rewrite_segment(
            segment,
            &[],
            &prefixes,
            RewriteContext::Normal,
            0,
            AtBypass::Stop,
        );
        let walks = outcome.walks;
        // The chain is deeper than `MAX_PREFIX_DEPTH`, so no walk reaches `xyz`
        // and nothing is decided. An exponential search over it would run into
        // the thousands of walks.
        assert!(walks < 50, "expected O(depth) walks, got {walks}");
        assert_eq!(outcome.edit, None);
        assert_eq!(super::rewrite_command(&chain, &[], &prefixes), None);
    }

    /// A trailing redirect can cut a command down to one env word (`env>f`
    /// leaves `env`, `FOO=1>f` leaves `FOO=1`). That is nothing to rewrite,
    /// whatever `exclude_commands` holds — including a pattern that would
    /// match the empty command left after the prefix.
    #[test]
    fn test_a_command_cut_down_to_an_env_word_is_left_alone() {
        for excluded in [vec![], vec!["^$".to_string()], vec!["env".to_string()]] {
            for cmd in ["env>f", "FOO=1>f", "env\x0b>f"] {
                assert_eq!(
                    super::rewrite_command(cmd, &excluded, &[]),
                    None,
                    "{cmd:?} with {excluded:?}"
                );
            }
        }
        // Only the cut segment is left alone; its neighbour is rewritten.
        assert_eq!(
            super::rewrite_command("git status; env>f", &[], &[]),
            Some("rtk git status; env>f".to_string())
        );
        assert_eq!(
            super::rewrite_command("FOO=1 git status>f", &[], &[]),
            Some("FOO=1 rtk git status>f".to_string())
        );
    }

    /// Several layers peeled, and only the decided command's own span edited:
    /// the quoted assignment, the wrapper and the redirect stay as written.
    #[test]
    fn test_emitter_keeps_quotes_and_redirect_untouched_around_a_peeled_wrapper() {
        assert_eq!(
            rewrite_command_no_prefixes(r#"GIT_SSH_COMMAND="ssh -v" timeout 5 git push 2>&1"#, &[]),
            Some(r#"GIT_SSH_COMMAND="ssh -v" timeout 5 rtk git push 2>&1"#.into())
        );
    }

    /// The layers of a walk over the whole of `text`, as [`rewrite_segment`]
    /// starts one, and the command under them.
    fn walk_text(text: &str, prefixes: &[String]) -> (Vec<(LayerKind, String)>, Option<String>) {
        let tokens = tokenize(text);
        let words = words(text, &tokens);
        let line = Line {
            text,
            words: &words,
            tokens: &tokens,
        };
        let walk = Walk::run(&line, prefixes, 0, Position::START, 0, AtBypass::Stop);
        let span = |from: usize, to: usize| text[words[from].start..words[to - 1].end].to_string();
        let layers = walk
            .layers
            .iter()
            .map(|layer| (layer.kind, span(layer.word, layer.end)))
            .collect();
        let command = walk
            .command()
            .filter(|&at| at < words.len())
            .map(|at| span(at, words.len()));
        (layers, command)
    }

    /// Every layer is a range of the words of the segment's one lex, each
    /// read at the position the one before it left.
    #[test]
    fn test_the_walk_peels_layers_as_ranges_of_the_segments_words() {
        let (layers, command) = walk_text("FOO=1 noglob timeout 5 uv run git status", &[]);
        assert_eq!(
            layers,
            vec![
                (LayerKind::Assignments, "FOO=1".to_string()),
                (LayerKind::Precommand, "noglob".to_string()),
                (LayerKind::ProcessWrapper, "timeout 5".to_string()),
                (LayerKind::RoutableWrapper, "uv run".to_string()),
            ]
        );
        assert_eq!(command.as_deref(), Some("git status"));

        let (layers, command) = walk_text("time -p then A=1 env B=2 nice -5 git status", &[]);
        assert_eq!(
            layers,
            vec![
                (LayerKind::ReservedWord, "time -p".to_string()),
                (LayerKind::ReservedWord, "then".to_string()),
                (LayerKind::Assignments, "A=1 env B=2".to_string()),
                (LayerKind::ProcessWrapper, "nice -5".to_string()),
            ]
        );
        assert_eq!(command.as_deref(), Some("git status"));

        let prefixes = vec!["docker exec c".to_string()];
        let (layers, command) = walk_text("docker exec c A=1 git status", &prefixes);
        assert_eq!(
            layers,
            vec![
                (LayerKind::UserPrefix, "docker exec c".to_string()),
                (LayerKind::Assignments, "A=1".to_string()),
            ]
        );
        assert_eq!(command.as_deref(), Some("git status"));
    }

    /// A command ends where its last word does: a space or tab the last token
    /// holds, escaped or inside an unclosed quote, belongs to the command, and
    /// only the bare blanks after it are outside. Every reading of the command
    /// sees what a lex of that text alone gives.
    #[test]
    fn test_a_slice_ends_where_its_last_word_does() {
        for (text, expected) in [
            ("git status\\ ", "git status\\ "),
            ("git status 'abc  ", "git status 'abc  "),
            ("a\\\t  b\\  \t", "a\\\t  b\\ "),
            ("  git status \t\n", "git status"),
        ] {
            let tokens = tokenize(text);
            let slice = Slice::new(text, &tokens).expect("a command");
            let (trimmed, fresh) = tokenize_trimmed(text);
            assert_eq!(slice.as_str(), expected, "{text:?}");
            assert_eq!(trimmed, expected, "{text:?}");
            assert_eq!(slice.argv(), shell_split(trimmed), "{text:?}");
            assert_eq!(
                slice
                    .tokens
                    .iter()
                    .filter(|t| !t.is_blank())
                    .map(|t| t.value)
                    .collect::<Vec<_>>(),
                fresh
                    .iter()
                    .filter(|t| !t.is_blank())
                    .map(|t| t.value)
                    .collect::<Vec<_>>(),
                "{text:?}"
            );
        }
        assert!(Slice::new(" \t\n ", &tokenize(" \t\n ")).is_none());
    }

    #[test]
    fn test_trailing_redirects_start_at_the_first_of_the_trailing_run() {
        for (text, expected) in [
            ("git status 2>&1", Some("2>&1")),
            ("git status >out 2>&1", Some(">out 2>&1")),
            ("git status > out", Some("> out")),
            ("git status", None),
            ("git >out status", None),
            ("git status # note", Some("# note")),
            ("git status 2>&1 # note", Some("2>&1 # note")),
            // `2>&1` takes no word, so the word after it is the command's.
            ("head -5 f 2>&1 g", None),
            ("head -5 f 2>&1 g >out", Some(">out")),
        ] {
            let tokens = tokenize(text);
            let slice = Slice::new(text, &tokens).expect("a command");
            assert_eq!(
                slice.trailing_redirect_start().map(|at| &text[at..]),
                expected,
                "{text:?}"
            );
        }
    }

    #[test]
    fn test_rtk_as_a_wrapper_operand_reads_the_same_however_it_is_quoted() {
        for cmd in [
            "/usr/bin/time -o rtk git status",
            "/usr/bin/time -o 'rtk' git status",
            "/usr/bin/time -o \"rtk\" git status",
        ] {
            assert_eq!(rewrite_command_no_prefixes(cmd, &[]), None, "{cmd:?}");
        }
    }

    #[test]
    fn test_a_word_after_a_duplicated_fd_stays_an_argument() {
        // Two files, which one `rtk read` would not read.
        assert_eq!(rewrite_command_no_prefixes("head -5 f g 2>&1", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("head -5 f 2>&1 g", &[]), None);
    }

    #[test]
    fn test_sudo_with_builtin_not_rewritten() {
        // A leading sudo blocks the rewrite even when a transparent builtin follows.
        assert_eq!(
            rewrite_command_no_prefixes("sudo noglob git status", &[]),
            None
        );
    }

    #[test]
    fn test_process_wrapper_rewrites_inner_command() {
        for (input, expected) in [
            ("timeout 300 cargo test", "timeout 300 rtk cargo test"),
            ("time cargo build", "time rtk cargo build"),
            ("nice -n 10 cargo test", "nice -n 10 rtk cargo test"),
            ("nohup cargo build", "nohup rtk cargo build"),
            (
                "/usr/bin/timeout 300 cargo test",
                "/usr/bin/timeout 300 rtk cargo test",
            ),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(input, &[]),
                Some(expected.into()),
                "{}",
                input
            );
        }
    }

    #[test]
    fn test_process_wrapper_option_forms() {
        for (input, expected) in [
            (
                "timeout -k 5s 300 cargo test",
                "timeout -k 5s 300 rtk cargo test",
            ),
            (
                "timeout -k5s 300 cargo test",
                "timeout -k5s 300 rtk cargo test",
            ),
            (
                "timeout --kill-after=5s 300 cargo test",
                "timeout --kill-after=5s 300 rtk cargo test",
            ),
            (
                "timeout --preserve-status 300 cargo test",
                "timeout --preserve-status 300 rtk cargo test",
            ),
            ("timeout -- 300 cargo test", "timeout -- 300 rtk cargo test"),
            ("time -p cargo build", "time -p rtk cargo build"),
            (
                "/usr/bin/time -f %e cargo build",
                "/usr/bin/time -f %e rtk cargo build",
            ),
            ("nice -n10 cargo test", "nice -n10 rtk cargo test"),
            ("nice -10 cargo test", "nice -10 rtk cargo test"),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(input, &[]),
                Some(expected.into()),
                "{}",
                input
            );
        }
    }

    #[test]
    fn test_process_wrapper_unknown_option_is_passthrough() {
        assert_eq!(
            rewrite_command_no_prefixes("timeout --unknown 300 cargo test", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("nice --unknown cargo test", &[]),
            None
        );
    }

    #[test]
    fn test_process_wrapper_with_unsupported_inner_command_is_passthrough() {
        assert_eq!(
            rewrite_command_no_prefixes("timeout 300 mycustombinary --flag", &[]),
            None
        );
    }

    #[test]
    fn test_process_wrapper_never_doubles_rtk() {
        assert_eq!(
            rewrite_command_no_prefixes("timeout rtk cargo test", &[]),
            None
        );
    }

    #[test]
    fn test_process_wrapper_without_inner_command_is_passthrough() {
        assert_eq!(rewrite_command_no_prefixes("timeout 300", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("time", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("timeout -k 5s", &[]), None);
    }

    #[test]
    fn test_process_wrapper_refuses_shell_syntax() {
        for input in [
            "timeout 300 >out.log cargo test",
            "timeout 300 $(which cargo) test",
            "timeout 300 */bin/cargo test",
        ] {
            assert_eq!(rewrite_command_no_prefixes(input, &[]), None, "{}", input);
        }
    }

    /// A wrapper cannot peel a `(`, but it does not have to: the subshell is a
    /// boundary, so the commands inside it are rewritten where they stand and
    /// the wrapper keeps wrapping the subshell.
    #[test]
    fn test_a_wrapper_around_a_subshell_rewrites_inside_it() {
        assert_eq!(
            rewrite_command_no_prefixes("time (cargo build)", &[]),
            Some("time (rtk cargo build)".into())
        );
    }

    #[test]
    fn test_stdbuf_is_not_a_process_wrapper() {
        assert_eq!(
            rewrite_command_no_prefixes("stdbuf -oL cargo test", &[]),
            None
        );
    }

    /// The gate reads past `xargs`; the rewrite never does, since `xargs rtk
    /// git status` would run rtk once per input item.
    #[test]
    fn test_xargs_is_not_a_process_wrapper() {
        assert_eq!(rewrite_command_no_prefixes("xargs git status", &[]), None);
    }

    #[test]
    fn test_process_wrapper_composes_with_prefixes_and_compounds() {
        assert_eq!(
            rewrite_command_no_prefixes("CI=1 timeout 300 cargo test", &[]),
            Some("CI=1 timeout 300 rtk cargo test".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("nice -n 10 timeout 300 cargo test", &[]),
            Some("nice -n 10 timeout 300 rtk cargo test".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("timeout 300 cargo test && time git status", &[]),
            Some("timeout 300 rtk cargo test && time rtk git status".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("command timeout 300 git status", &[]),
            Some("command timeout 300 rtk git status".into())
        );
    }

    #[test]
    fn test_process_wrapper_rewrite_is_idempotent() {
        assert_eq!(
            rewrite_command_no_prefixes("timeout 300 rtk cargo test", &[]),
            None
        );
    }

    #[test]
    fn test_process_wrapper_keeps_pipeline_context() {
        assert_eq!(
            rewrite_command_no_prefixes("timeout 300 git log | head -5", &[]),
            Some("timeout 300 rtk git log | head -5".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("cargo test | timeout 5 grep error", &[]),
            Some("cargo test | timeout 5 rtk grep error".into())
        );
    }

    #[test]
    fn test_process_wrapper_respects_exclusions() {
        assert_eq!(
            rewrite_command_no_prefixes("timeout 300 cargo test", &["cargo test".to_string()]),
            None
        );
    }

    #[test]
    fn test_transparent_prefix_multiple_configured() {
        let prefixes = vec!["shadowenv exec --".to_string(), "direnv exec .".to_string()];
        assert_eq!(
            super::rewrite_command("direnv exec . git status", &[], &prefixes),
            Some("direnv exec . rtk git status".into())
        );
    }

    #[test]
    fn test_transparent_prefixes_normalize_once() {
        let prefixes = vec![
            "  docker exec mycontainer  ".to_string(),
            "".to_string(),
            "docker".to_string(),
            "docker exec mycontainer".to_string(),
        ];
        assert_eq!(
            normalize_transparent_prefixes(&prefixes),
            vec!["docker exec mycontainer".to_string(), "docker".to_string()]
        );
    }

    #[test]
    fn test_transparent_prefix_overlapping_entries_use_longest_match() {
        let prefixes = vec!["docker".to_string(), "docker exec app".to_string()];
        assert_eq!(
            super::rewrite_command("docker exec app git status", &[], &prefixes),
            Some("docker exec app rtk git status".into())
        );
    }

    #[test]
    fn test_transparent_prefix_whole_word_matching() {
        // A prefix `"foo"` must NOT match `"foobar git status"`.
        let prefixes = vec!["foo".to_string()];
        assert_eq!(
            super::rewrite_command("foobar git status", &[], &prefixes),
            None
        );
    }

    #[test]
    fn test_transparent_prefix_empty_rest_returns_none() {
        let prefixes = vec!["shadowenv exec --".to_string()];
        assert_eq!(
            super::rewrite_command("shadowenv exec --", &[], &prefixes),
            None
        );
    }

    #[test]
    fn test_transparent_prefix_empty_entry_is_skipped() {
        // A blank entry in the config should not cause spurious matches or panics.
        let prefixes = vec!["".to_string(), "   ".to_string()];
        assert_eq!(
            super::rewrite_command("git status", &[], &prefixes),
            Some("rtk git status".into())
        );
    }

    #[test]
    fn test_transparent_prefix_inside_compound() {
        // Each segment of `&&` / `;` should independently get prefix-stripped.
        let prefixes = vec!["shadowenv exec --".to_string()];
        assert_eq!(
            super::rewrite_command(
                "shadowenv exec -- git status && shadowenv exec -- cargo test",
                &[],
                &prefixes
            ),
            Some("shadowenv exec -- rtk git status && shadowenv exec -- rtk cargo test".into())
        );
    }

    #[test]
    fn test_transparent_prefix_respects_excluded() {
        // An excluded inner command should still produce no rewrite even behind
        // a transparent prefix.
        let prefixes = vec!["shadowenv exec --".to_string()];
        let excluded = vec!["git".to_string()];
        assert_eq!(
            super::rewrite_command("shadowenv exec -- git status", &excluded, &prefixes),
            None
        );
    }

    #[test]
    fn test_transparent_prefix_recursion_bounded() {
        // A prefix that could recurse forever (e.g. one that maps to itself)
        // must terminate once MAX_PREFIX_DEPTH is reached.
        let prefixes = vec!["wrap".to_string()];
        let mut cmd = String::new();
        for _ in 0..(MAX_PREFIX_DEPTH + 2) {
            cmd.push_str("wrap ");
        }
        cmd.push_str("git status");
        // Doesn't matter exactly what it returns — just that it doesn't stack-
        // overflow or loop forever. Exercise the code path.
        let _ = super::rewrite_command(&cmd, &[], &prefixes);
    }

    #[test]
    fn test_python3_m_pytest() {
        assert_eq!(
            rewrite_command_no_prefixes("python3 -m pytest tests/", &[]),
            Some("rtk pytest tests/".into())
        );
    }

    #[test]
    fn test_pip_show() {
        assert_eq!(
            rewrite_command_no_prefixes("pip show flask", &[]),
            Some("rtk pip show flask".into())
        );
    }

    #[test]
    fn test_gt_graphite() {
        assert_eq!(
            rewrite_command_no_prefixes("gt log", &[]),
            Some("rtk gt log".into())
        );
    }

    #[test]
    fn test_command_no_longer_ignored() {
        assert_ne!(
            classify_command("command git status"),
            Classification::Ignored
        );
    }

    // --- Pipe + operator rewrite ---

    #[test]
    fn test_rewrite_pipe_then_and() {
        assert_eq!(
            rewrite_command_no_prefixes("git log | head -5 && git stash", &[]),
            Some("rtk git log | head -5 && rtk git stash".into())
        );
    }

    #[test]
    fn test_rewrite_pipe_then_semicolon() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test | head; git status", &[]),
            Some("rtk cargo test | head; rtk git status".into())
        );
    }

    #[test]
    fn test_rewrite_pipe_then_or() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test | grep FAIL || git stash", &[]),
            Some("cargo test | rtk grep FAIL || rtk git stash".into())
        );
    }

    #[test]
    fn test_rewrite_env_pipe_then_and() {
        assert_eq!(
            rewrite_command_no_prefixes(
                "RUST_BACKTRACE=1 cargo test 2>&1 | grep FAILED && git stash",
                &[]
            ),
            Some("RUST_BACKTRACE=1 cargo test 2>&1 | rtk grep FAILED && rtk git stash".into())
        );
    }

    #[test]
    fn test_rewrite_and_then_pipe() {
        assert_eq!(
            rewrite_command_no_prefixes("git status && cargo test | grep FAIL", &[]),
            Some("rtk git status && cargo test | rtk grep FAIL".into())
        );
    }

    #[test]
    fn test_rewrite_multi_pipe_then_and() {
        assert_eq!(
            rewrite_command_no_prefixes("git log | head | tail && git status", &[]),
            Some("rtk git log | head | tail && rtk git status".into())
        );
    }

    #[test]
    fn test_rewrite_pipeline_final_normalizes_prefixes() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test | FOO=1 command grep FAILED", &[]),
            Some("cargo test | FOO=1 command rtk grep FAILED".into())
        );
        assert_eq!(
            super::rewrite_command(
                "cargo test | docker exec tools grep FAILED",
                &[],
                &["docker exec tools".into()]
            ),
            Some("cargo test | docker exec tools rtk grep FAILED".into())
        );
    }

    #[test]
    fn test_rewrite_opaque_grouped_pipeline_stays_raw() {
        assert_eq!(
            rewrite_command_no_prefixes("echo x | { cat; git log; } | grep feat", &[]),
            None
        );
    }

    /// Only command text pipes or groups commands: a `case` pattern's `|` and
    /// brackets, and a `[[ ]]` regex's, leave the line to the rewrite, while
    /// a subshell next to a pipe still keeps it raw.
    #[test]
    fn test_rewrite_pattern_and_regex_brackets_group_nothing() {
        assert_rewrites(&[
            (
                "[[ $y =~ ^(a|b)$ ]] && git status",
                Some("[[ $y =~ ^(a|b)$ ]] && rtk git status"),
            ),
            (
                "[[ $y =~ (a|b) ]] && git status | head",
                Some("[[ $y =~ (a|b) ]] && rtk git status | head"),
            ),
            (
                "case $y in a|b) git status;; esac",
                Some("case $y in a|b) rtk git status;; esac"),
            ),
            (
                "case $y in (a|b) git status | head;; esac",
                Some("case $y in (a|b) rtk git status | head;; esac"),
            ),
            (
                "case $y in @(a|b)) git status | head;; esac",
                Some("case $y in @(a|b)) rtk git status | head;; esac"),
            ),
            ("(ls) | head", None),
            ("ls | (head)", None),
            ("case $y in a) (ls) | head;; esac", None),
        ]);
    }

    /// Word text is one word's, never a command: an extglob group, an array
    /// literal and a `${ }` keep their text as written, and nothing inside
    /// one ends the command it belongs to.
    #[test]
    fn test_rewrite_leaves_word_text_as_written() {
        assert_rewrites(&[
            ("x=(git status)", None),
            ("declare -a a=(git status)", None),
            ("a+=(git status) && ls", Some("a+=(git status) && rtk ls")),
            ("arr=(a b) git status", Some("arr=(a b) rtk git status")),
            ("arr=(a b); git status", Some("arr=(a b); rtk git status")),
            ("ls !(ls)", Some("rtk ls !(ls)")),
            ("git log !(a) && ls", Some("rtk git log !(a) && rtk ls")),
            ("ls ?((ls))", Some("rtk ls ?((ls))")),
            (
                "ls x@(a;b)&&git status",
                Some("rtk ls x@(a;b)&&rtk git status"),
            ),
            // Word text's `|` and brackets count as a pipe and a group.
            ("ls @(a|b) && git status", None),
            (
                "ls ${x-;ls }; git status",
                Some("rtk ls ${x-;ls }; rtk git status"),
            ),
            (
                "ls ${y+git status} && git status",
                Some("rtk ls ${y+git status} && rtk git status"),
            ),
            ("git log ${x:-a b} | head", None),
            (
                "x=(${y-a b} c) && git status",
                Some("x=(${y-a b} c) && rtk git status"),
            ),
        ]);
    }

    /// `time` after `|` or `|&` is the program `time`, so a `[[` after it is
    /// an argument and `||` ends that command.
    #[test]
    fn test_rewrite_reads_time_after_a_pipe_as_a_program() {
        assert_rewrites(&[
            (
                "ls | time [[ -f a || ls ]]",
                Some("ls | time [[ -f a || rtk ls ]]"),
            ),
            (
                "ls |& time [[ -f a || ls ]]",
                Some("ls |& time [[ -f a || rtk ls ]]"),
            ),
            (
                "ls | time -p [[ -f a || ls ]]",
                Some("ls | time -p [[ -f a || rtk ls ]]"),
            ),
            (
                "ls && time [[ -f a || ls ]] && ls",
                Some("rtk ls && time [[ -f a || ls ]] && rtk ls"),
            ),
            // The stage runs the program `time`, which no rule takes.
            ("ls | time git status", None),
            ("ls | time -p git status", None),
            ("git log | time head", None),
        ]);
    }

    /// In a `case` pattern or a `[[ ]]` expression, word text is text of one
    /// of its words: a `)`, a `|` or a `]]` in a `${ }` ends nothing.
    #[test]
    fn test_rewrite_reads_word_text_in_patterns_and_expressions() {
        assert_rewrites(&[
            (
                "case $x in ${y:-a)b}) ls;; esac",
                Some("case $x in ${y:-a)b}) rtk ls;; esac"),
            ),
            (
                "case $x in ${y:-a|b}) ls;; esac",
                Some("case $x in ${y:-a|b}) rtk ls;; esac"),
            ),
            (
                "case $x in ${y-a) ls;; b}) git status;; esac",
                Some("case $x in ${y-a) ls;; b}) rtk git status;; esac"),
            ),
            ("[[ ${x- ]] } == a || ls ]]", None),
            (
                "[[ ${x-)} == a || ls ]] && ls",
                Some("[[ ${x-)} == a || ls ]] && rtk ls"),
            ),
            (
                "[[ ${x-a ]] || ls } ]] && git status",
                Some("[[ ${x-a ]] || ls } ]] && rtk git status"),
            ),
        ]);
    }

    #[test]
    fn test_rewrite_stderr_pipe_stays_raw() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test |& grep FAILED", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("cargo test | grep FAILED |& wc -l", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("cargo test |& grep FAILED && git status", &[]),
            Some("cargo test |& grep FAILED && rtk git status".into())
        );
    }

    // --- line-continuation handling (issue #1564) ---

    #[test]
    fn test_rewrite_leading_backslash_newline() {
        // The exact reproduction from #1564: a leading `\<NL>` made
        // the matcher see `\` as the command and bail out.
        assert_eq!(
            rewrite_command_no_prefixes("\\\ngit diff HEAD~1", &[]),
            Some("rtk git diff HEAD~1".into())
        );
    }

    #[test]
    fn test_rewrite_keeps_a_quoted_backslash_newline() {
        // Inside single quotes `\` escapes nothing, so the message keeps both
        // bytes; joining them would commit a different message.
        assert_eq!(
            rewrite_command_no_prefixes("git commit -m 'a\\\nb'", &[]),
            Some("rtk git commit -m 'a\\\nb'".into())
        );
        // The shell a wrapper starts joins its script's continuation.
        assert_eq!(
            rewrite_command_no_prefixes("bash -c 'git \\\nstatus'", &[]),
            Some("bash -c 'rtk git status'".into())
        );
    }

    #[test]
    fn test_rewrite_refuses_a_continuation_bash_reads_otherwise() {
        // Bash keeps the newline in `$[…]`, where joining it would make a
        // substitution of `$(rm -rf Y)`.
        assert_eq!(
            rewrite_command_no_prefixes("ls -l \"$[$'$\\\n(rm -rf Y)']\"", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_leading_backslash_crlf() {
        // Not a continuation: the `\` escapes the `\r`, and the `\n` after it
        // ends that command, as bash runs it. The command on the next line is
        // rewritten on its own.
        assert_eq!(
            rewrite_command_no_prefixes("\\\r\ngit diff HEAD~1", &[]),
            Some("\\\r\nrtk git diff HEAD~1".into())
        );
    }

    #[test]
    fn test_rewrite_internal_backslash_newline() {
        // Embedded line continuation between subcommand and args:
        // `git diff \<NL>HEAD~1` is exactly equivalent to
        // `git diff HEAD~1` per bash semantics.
        assert_eq!(
            rewrite_command_no_prefixes("git diff \\\nHEAD~1", &[]),
            Some("rtk git diff HEAD~1".into())
        );
    }

    #[test]
    fn test_rewrite_backslash_newline_with_indent() {
        // Continuation followed by indentation — also collapsed.
        assert_eq!(
            rewrite_command_no_prefixes("git \\\n    diff HEAD~1", &[]),
            Some("rtk git diff HEAD~1".into())
        );
    }

    #[test]
    fn test_rewrite_no_line_continuation_unchanged() {
        // Sanity check: a command without any `\<NL>` should match
        // unchanged. This pins that the normalization step does not
        // regress the no-op fast path.
        assert_eq!(
            rewrite_command_no_prefixes("git diff HEAD~1", &[]),
            Some("rtk git diff HEAD~1".into())
        );
    }

    // --- PHP tooling ---

    #[test]
    fn test_classify_phpunit() {
        assert!(matches!(
            classify_command("phpunit tests/"),
            Classification::Supported {
                rtk_equivalent: "rtk phpunit",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_vendor_bin_phpunit() {
        assert!(matches!(
            classify_command("vendor/bin/phpunit --filter EmailTest"),
            Classification::Supported {
                rtk_equivalent: "rtk phpunit",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_php_vendor_bin_phpunit() {
        assert!(matches!(
            classify_command("php vendor/bin/phpunit tests/"),
            Classification::Supported {
                rtk_equivalent: "rtk phpunit",
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_phpunit() {
        assert_eq!(
            rewrite_command_no_prefixes("phpunit tests/", &[]),
            Some("rtk phpunit tests/".into())
        );
    }

    #[test]
    fn test_rewrite_vendor_bin_phpunit() {
        assert_eq!(
            rewrite_command_no_prefixes("vendor/bin/phpunit --filter EmailTest", &[]),
            Some("rtk phpunit --filter EmailTest".into())
        );
    }

    #[test]
    fn test_rewrite_dotslash_vendor_bin() {
        // `./vendor/bin/<tool>` is the common Laravel invocation form. classify
        // normalizes the leading `./`, but the rewrite strips literal prefixes,
        // so the `./vendor/bin/<tool>` prefix must be present or rewrite no-ops.
        assert_eq!(
            rewrite_command_no_prefixes("./vendor/bin/pint --test", &[]),
            Some("rtk pint --test".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("./vendor/bin/pest tests/", &[]),
            Some("rtk pest tests/".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("./vendor/bin/paratest", &[]),
            Some("rtk paratest".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("./vendor/bin/ecs check", &[]),
            Some("rtk ecs check".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("./vendor/bin/phpunit --filter EmailTest", &[]),
            Some("rtk phpunit --filter EmailTest".into())
        );
    }

    #[test]
    fn test_rewrite_php_tool_invocation_forms() {
        // phpunit carries the full matrix: php wrapper, ./, plain bin/, vendor/bin.
        // `decide` normalizes each to the same canonical rewrite.
        for cmd in [
            "phpunit tests/",
            "vendor/bin/phpunit tests/",
            "./vendor/bin/phpunit tests/",
            "bin/phpunit tests/",
            "./bin/phpunit tests/",
            "php vendor/bin/phpunit tests/",
            "php phpunit tests/",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                Some("rtk phpunit tests/".into()),
                "form: {cmd}"
            );
        }

        // pest/pint/ecs/paratest use the simpler variant: ./ and vendor/bin only.
        for cmd in ["pint", "vendor/bin/pint", "./vendor/bin/pint", "./pint"] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                Some("rtk pint".into()),
                "form: {cmd}"
            );
        }
        // Forms the simpler variant intentionally does not accept (no php
        // wrapper, no plain bin/) — must not rewrite rather than misfire.
        assert_eq!(
            rewrite_command_no_prefixes("php vendor/bin/pint", &[]),
            None
        );
        assert_eq!(rewrite_command_no_prefixes("bin/pint", &[]), None);
    }

    #[test]
    fn test_classify_phpstan() {
        assert!(matches!(
            classify_command("vendor/bin/phpstan analyse src/"),
            Classification::Supported {
                rtk_equivalent: "rtk phpstan",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_phpstan_direct() {
        assert!(matches!(
            classify_command("phpstan analyse --level=9"),
            Classification::Supported {
                rtk_equivalent: "rtk phpstan",
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_phpstan_vendor_bin() {
        assert_eq!(
            rewrite_command_no_prefixes("vendor/bin/phpstan analyse src/", &[]),
            Some("rtk phpstan analyse src/".into())
        );
    }

    #[test]
    fn test_rewrite_phpstan_php_prefix() {
        assert_eq!(
            rewrite_command_no_prefixes("php vendor/bin/phpstan analyse", &[]),
            Some("rtk phpstan analyse".into())
        );
    }

    #[test]
    fn test_rewrite_phpstan_version_not_rewritten() {
        assert_eq!(rewrite_command_no_prefixes("phpstan --version", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("phpstan list", &[]), None);
        assert_eq!(
            rewrite_command_no_prefixes("phpstan clear-result-cache", &[]),
            None
        );
    }

    #[test]
    fn test_classify_pest() {
        assert!(matches!(
            classify_command("vendor/bin/pest tests/"),
            Classification::Supported {
                rtk_equivalent: "rtk pest",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_pint() {
        assert!(matches!(
            classify_command("vendor/bin/pint --test"),
            Classification::Supported {
                rtk_equivalent: "rtk pint",
                ..
            }
        ));
    }

    #[test]
    fn test_php_artisan_rewrites() {
        assert!(matches!(
            classify_command("php artisan migrate"),
            Classification::Supported {
                rtk_equivalent: "rtk php",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_phpt_run_tests() {
        assert!(matches!(
            classify_command("php run-tests.php Zend/tests/"),
            Classification::Supported {
                rtk_equivalent: "rtk phpt",
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_phpt_run_tests() {
        assert_eq!(
            rewrite_command_no_prefixes("php run-tests.php Zend/tests/67468.phpt", &[]),
            Some("rtk phpt Zend/tests/67468.phpt".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("php run-tests.php", &[]),
            Some("rtk phpt".into())
        );
    }

    #[test]
    fn test_normalize_php_tool_command_custom_bin_dir() {
        use std::path::PathBuf;
        let dirs = vec![PathBuf::from("tools/bin"), PathBuf::from("vendor/bin")];
        assert_eq!(
            normalize_php_tool_command_with_dirs("tools/bin/phpunit tests/", &dirs),
            "phpunit tests/"
        );
        assert_eq!(
            normalize_php_tool_command_with_dirs("./tools/bin/pest", &dirs),
            "pest"
        );
    }

    /// `jj` is covered only by a TOML filter, never by the native RULES table,
    /// so the bare case pins the TOML branch of the rewrite path and keeps the
    /// wrapper assertions below from passing vacuously when TOML is disabled.
    /// #2375: wrappers are peeled before matching; `is_fully_anchored` in
    /// `core::toml_filter` is what keeps a filter off the wrapper itself.
    #[test]
    fn test_toml_filter_rewrites_bare_and_wrapped_invocations() {
        assert_eq!(
            rewrite_command_no_prefixes("jj log", &[]),
            Some("rtk jj log".into()),
        );
        assert_eq!(
            rewrite_command_no_prefixes("timeout 5 /usr/bin/jj log", &[]),
            Some("timeout 5 rtk /usr/bin/jj log".into()),
        );
        assert_eq!(
            rewrite_command_no_prefixes("nohup /opt/tools/jj log", &[]),
            Some("nohup rtk /opt/tools/jj log".into()),
        );
    }

    #[test]
    fn test_path_qualified_liquibase_is_not_rewritten() {
        // #3757 originally requested path-qualified rewriting, but registry
        // normalization currently classifies the basename without rewriting
        // the original argv[0]. Pin that existing behavior explicitly.
        assert_eq!(
            rewrite_command_no_prefixes("/usr/bin/liquibase update", &[]),
            None,
        );
    }

    // --- The walk over transparent layers ---

    #[test]
    fn test_bare_time_is_the_reserved_word_and_gnu_time_goes_through_a_path() {
        // Where a pipeline starts, bare `time` takes only `-p` and `--`, so
        // `-q` is the command it runs. Through a path it is GNU time.
        assert_eq!(rewrite_command_no_prefixes("time -q git status", &[]), None);
        assert_eq!(
            rewrite_command_no_prefixes("/usr/bin/time -q git status", &[]),
            Some("/usr/bin/time -q rtk git status".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("/usr/bin/time -pv cargo build", &[]),
            Some("/usr/bin/time -pv rtk cargo build".into())
        );
        assert_left_as_written(&[
            "time -pp git status",
            "time -p -p git status",
            "time time -v git status",
            "time -p time -v git status",
            "time -f %e git status",
            // A redirect ends `time`'s options, glued or not, and a command
            // behind a leading redirect is left as written.
            "time -p>out git status",
            "time -p >out git status",
            "time -->x git status",
            "time -p>out -- git status",
            "time -p&>out git status",
            "time -p<<<x git status",
            "time -p<(true) git status",
            "time -p>>out git status",
            "time -p<in git status",
        ]);
        assert_rewrites_to(&[
            ("time -- git status", "time -- rtk git status"),
            ("time -p -- git status", "time -p -- rtk git status"),
            ("time time git status", "time time rtk git status"),
        ]);
    }

    /// Behind a layer that runs a program, and in a later stage of a pipeline,
    /// bare `time` is GNU time, found by `$PATH`, with its own grammar.
    #[test]
    fn test_time_is_gnu_time_where_no_pipeline_starts() {
        assert_rewrites_to(&[
            ("FOO=1 time -v cargo build", "FOO=1 time -v rtk cargo build"),
            (
                "LC_ALL=C time -o log git status",
                "LC_ALL=C time -o log rtk git status",
            ),
            ("env time -f %e git status", "env time -f %e rtk git status"),
            (
                "exec time -f %e git status",
                "exec time -f %e rtk git status",
            ),
            ("nice time -v cargo build", "nice time -v rtk cargo build"),
            (
                "timeout 5 time -v git status",
                "timeout 5 time -v rtk git status",
            ),
            (
                "git log | time -v grep foo",
                "git log | time -v rtk grep foo",
            ),
            (
                "git log | time -f %e grep x",
                "git log | time -f %e rtk grep x",
            ),
            (
                "git log |\n  time -v grep foo",
                "git log |\n  time -v rtk grep foo",
            ),
            ("time -p git status", "time -p rtk git status"),
            ("FOO=1 time -p git status", "FOO=1 time -p rtk git status"),
        ]);
        // The first stage of a pipeline is where one starts: `-v` is the
        // command there.
        assert_eq!(
            rewrite_command_no_prefixes("time -v grep x | cat", &[]),
            None
        );
    }

    /// The command behind a reserved word bash runs a pipeline after is
    /// rewritten, and the reserved word stays as written.
    #[test]
    fn test_the_command_behind_a_reserved_word_is_rewritten() {
        assert_rewrites_to(&[
            (
                "if git diff --quiet; then git status; fi",
                "if rtk git diff --quiet; then rtk git status; fi",
            ),
            (
                "if true; then git status; else cargo build; fi",
                "if true; then rtk git status; else rtk cargo build; fi",
            ),
            (
                "until false; do git status; done",
                "until false; do rtk git status; done",
            ),
            (
                "for x in a b; do git status; done",
                "for x in a b; do rtk git status; done",
            ),
            (
                "while true; do time git status; done",
                "while true; do time rtk git status; done",
            ),
            ("then A=1 git status", "then A=1 rtk git status"),
        ]);
        assert_left_as_written(&[
            "coproc git status",
            "for x in git status",
            "case git in",
            "A=1 then git status",
        ]);
    }

    /// A command inside a compound command that a pipe joins to another
    /// command writes the compound's output, or reads its input: every
    /// command in any of its lists is left as written, the first and the
    /// later ones, a `case` arm's too. A compound no pipe joins is rewritten
    /// like any other list, and a pipeline inside one of its lists is read
    /// like any other pipeline.
    #[test]
    fn test_a_compound_a_pipe_joins_is_left_as_written() {
        assert_left_as_written(&[
            "for x in a; do git status; done | head",
            "while true; do time git status; done | cat",
            "git log | if true; then git status; fi",
            "for x in a; do git status; git log; done | wc -l",
            "if true; then git status; git log; fi | wc -l",
            "for x in a; do git status && git log; done | head",
            "case x in a) git log;; esac | wc -l",
            "case x in a) ls;; b) git status; git log;; esac | head",
            "if true; then :; else ls; git log; fi | wc -l",
            "while git status; do git log; ls; done | head",
            "for x in a; do if true; then ls; fi; git log; done | wc -l",
            "for x in a; do git status | head; git log; done | wc -l",
            "for x in a; do git log; done > out.txt | head",
            "ls | while read x; do git status; git log; done",
        ]);
        assert_rewrites_to(&[
            (
                "if true; then git status; fi; ls | head",
                "if true; then rtk git status; fi; rtk ls | head",
            ),
            (
                "if true; then git status; git log; fi; ls | head",
                "if true; then rtk git status; rtk git log; fi; rtk ls | head",
            ),
            (
                "case x in a) git log;; esac; ls | head",
                "case x in a) rtk git log;; esac; rtk ls | head",
            ),
            (
                "for x in a; do git status; done 2>/dev/null&ls|head",
                "for x in a; do rtk git status; done 2>/dev/null&rtk ls|head",
            ),
            (
                "case $y in a) git status | head;; b) git log;; esac",
                "case $y in a) rtk git status | head;; b) rtk git log;; esac",
            ),
            (
                "for x in a; do if true; then git log; fi | head; git status; done",
                "for x in a; do if true; then git log; fi | head; rtk git status; done",
            ),
            (
                "if true; then git status; fi | grep x",
                "if true; then git status; fi | rtk grep x",
            ),
            ("time git status | head", "time rtk git status | head"),
            (
                "for x in a; do git status; git log; done",
                "for x in a; do rtk git status; rtk git log; done",
            ),
            (
                "case x in a) git log;; esac",
                "case x in a) rtk git log;; esac",
            ),
        ]);
    }

    /// A compound command or a subshell right after `coproc` or `coproc
    /// NAME` is the coprocess's body, whose input and output are pipes: its
    /// commands are left as written, and the line's other commands are not.
    #[test]
    fn test_a_coprocess_body_is_left_as_written() {
        assert_left_as_written(&[
            "coproc while true; do git status; done",
            "coproc for x in a; do git status; done",
            "coproc NAME while true; do git status; done",
            "coproc NAME for x in a; do git status; done",
            "coproc if true; then git status; fi",
            "coproc case x in a) git status;; esac",
            "coproc ( git status )",
            "coproc (git status)",
            "coproc ( git status; git log )",
            "coproc ( git status && git log )",
            "coproc NAME ( git log )",
            "coproc NAME (git log; git status)",
            "coproc ( (git status) )",
            "coproc ( while true; do git status; done )",
            "coproc ( git status",
            // A name of several tokens is still one word.
            "coproc NAME$x while true; do git status; done",
            "coproc NAME$x until false; do git status; done",
            "coproc NAME$x for x in a; do git status; done",
            "coproc NAME$x select x in a; do git status; done",
            "coproc NAME$x if true; then git status; fi",
            "coproc NAME${x} while true; do git status; done",
            "coproc NAME${x} until false; do git status; done",
            "coproc NAME${x} for x in a; do git status; done",
            "coproc NAME${x} select x in a; do git status; done",
            "coproc NAME${x} if true; then git status; fi",
            "coproc NAME$x ( git status )",
            "coproc NAME${x} ( git status )",
            "coproc NAME$(echo x) while true; do git status; done",
            "coproc ${x} ( git status )",
            "coproc NAME$x$y ( git status )",
            "coproc N{a} ( git status )",
            "coproc N* if true; then git status; fi",
            "coproc NAME@(x)y while true; do git status; done",
        ]);
        assert_rewrites_to(&[
            (
                "git status | head; coproc while true; do git log; done",
                "rtk git status | head; coproc while true; do git log; done",
            ),
            (
                "coproc while true; do git log; done; git status",
                "coproc while true; do git log; done; rtk git status",
            ),
            (
                "coproc NAME while true; do git log; done; git status",
                "coproc NAME while true; do git log; done; rtk git status",
            ),
            (
                "coproc ( git log ); git status",
                "coproc ( git log ); rtk git status",
            ),
            (
                "coproc NAME ( git log ) && git status",
                "coproc NAME ( git log ) && rtk git status",
            ),
            (
                "coproc N{a} ( git log ); git status",
                "coproc N{a} ( git log ); rtk git status",
            ),
            ("ls; ( git status )", "rtk ls; ( rtk git status )"),
        ]);
    }

    /// A compound command one line of a block opens and a later line closes
    /// holds the lines between: when a pipe joins it to another command, the
    /// commands on all of them are left as written, and the block's other
    /// commands are not.
    #[test]
    fn test_a_compound_across_lines_that_a_pipe_joins_is_left_as_written() {
        assert_rewrites_to(&[
            (
                "ls; while true; do\ngit status\nls; done | wc -l",
                "rtk ls; while true; do\ngit status\nls; done | wc -l",
            ),
            (
                "ls; for x in a; do\ngit status\ngit log; done | head",
                "rtk ls; for x in a; do\ngit status\ngit log; done | head",
            ),
            (
                "ls | while read x; do\ngit status\ngit log; done; ls",
                "ls | while read x; do\ngit status\ngit log; done; rtk ls",
            ),
            (
                "ls; while true; do\ngit status\nls; done",
                "rtk ls; while true; do\nrtk git status\nrtk ls; done",
            ),
            (
                "ls; while true; do\ngit status\nls; done; ls | head",
                "rtk ls; while true; do\nrtk git status\nrtk ls; done; rtk ls | head",
            ),
            (
                "ls; for x in a; do git status; done\nls | head",
                "rtk ls; for x in a; do rtk git status; done\nrtk ls | head",
            ),
        ]);
    }

    /// `--` is read as `arg_tokenizer` reads the one argument, once the shell
    /// has resolved its quotes.
    #[test]
    fn test_dash_dash_is_the_tokenizers_separator() {
        for word in ["--", "'--'", "\"--\""] {
            assert!(is_dash_dash(word), "{word:?}");
        }
        for word in ["-", "---", "--x", "--=", "x"] {
            assert!(!is_dash_dash(word), "{word:?}");
        }
    }

    /// A user prefix never takes a reserved word the walk steps over: the
    /// word after `time`'s options is the command, whatever a prefix says.
    #[test]
    fn test_a_reserved_word_is_no_prefixs_to_claim() {
        let prefixes = vec!["time -v".to_string(), "then x".to_string()];
        for cmd in ["time -v git status", "then x git status"] {
            assert_eq!(super::rewrite_command(cmd, &[], &prefixes), None, "{cmd:?}");
        }
    }

    #[test]
    fn test_bare_uv_run_with_no_inner_command_is_not_rewritten() {
        assert_eq!(rewrite_command_no_prefixes("uv run", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("uv run  ", &[]), None);
    }

    /// A quoted value that holds ` rtk ` is one word, not the word `rtk`.
    #[test]
    fn test_double_wrap_guard_checks_shell_words_not_blank_split_text() {
        assert_eq!(
            rewrite_command_no_prefixes(r#"/usr/bin/time -f "%e rtk %U" git status"#, &[]),
            Some(r#"/usr/bin/time -f "%e rtk %U" rtk git status"#.into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("timeout 5 rtk git status", &[]),
            None
        );
    }

    /// GNU nice has no `+N` spelling, so `+5` is the program it runs.
    #[test]
    fn test_nice_plus_prefixed_number_is_not_rewritten() {
        assert_eq!(rewrite_command_no_prefixes("nice +5 cargo test", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("nice +5 git status", &[]), None);
    }

    /// A run of `NAME=value` and `env` words is one layer however long, so it
    /// does not use up the depth budget.
    #[test]
    fn test_one_layer_per_assignment_run() {
        assert_eq!(
            rewrite_command_no_prefixes("env env env env env env env env env env git status", &[]),
            Some("env env env env env env env env env env rtk git status".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes(
                "A=1 env B=2 env C=3 timeout 5 nice -n 5 command git status",
                &[]
            ),
            Some("A=1 env B=2 env C=3 timeout 5 nice -n 5 command rtk git status".into())
        );
    }

    #[test]
    fn test_process_wrapper_2375_and_3574_regression_rows() {
        assert_rewrites_to(&[
            ("nice -n 10 ls -la", "nice -n 10 rtk ls -la"),
            ("time git log --oneline -5", "time rtk git log --oneline -5"),
            (
                "timeout 30 gh run view 123 --log-failed",
                "timeout 30 rtk gh run view 123 --log-failed",
            ),
            (
                "timeout 60 php artisan tinker",
                "timeout 60 rtk php artisan tinker",
            ),
            ("nohup git status", "nohup rtk git status"),
        ]);
    }

    #[test]
    fn test_a_wrapper_head_with_an_expansion_or_a_glob_is_no_wrapper() {
        assert_left_as_written(&[
            "*/timeout 300 git status",
            "${D}/timeout 300 git status",
            "$D/timeout 300 git status",
            "/usr/*/time git status",
        ]);
        // An unbraced `$NAME` glued to the operand is one word, which fills it.
        assert_eq!(
            rewrite_command_no_prefixes("timeout 5$UNIT git status", &[]),
            Some("timeout 5$UNIT rtk git status".into())
        );
    }

    #[test]
    fn test_rewrite_env_prefixed_commands() {
        assert_rewrites_to(&[
            ("NODE_ENV=test git status", "NODE_ENV=test rtk git status"),
            (
                "PRISMA_USER_CONSENT=\"yes\" pnpm install",
                "PRISMA_USER_CONSENT=\"yes\" rtk pnpm install",
            ),
        ]);
    }

    /// `NAME=value` is an assignment only where a simple command starts:
    /// behind `timeout`, `nice`, `exec` or `uv run` it is a program's name.
    /// `env` is a program found wherever it sits, so its own operands are its
    /// own anywhere.
    #[test]
    fn test_shell_assignment_position_gating() {
        assert_left_as_written(&[
            "timeout 300 A=1 git status",
            "nice FOO=1 git status",
            "exec A=1 git status",
            "uv run A=1 pytest",
            "noglob A=1 git status",
        ]);
        assert_eq!(
            rewrite_command_no_prefixes("timeout 5 env A=1 git status", &[]),
            Some("timeout 5 env A=1 rtk git status".into())
        );
        // A later pipeline stage starts its own simple command.
        assert_eq!(
            rewrite_command_no_prefixes("cargo test | FOO=1 command grep FAILED", &[]),
            Some("cargo test | FOO=1 command rtk grep FAILED".into())
        );
    }

    /// Once `timeout`'s one operand is read, its own options are over: `-s`
    /// and `--` there are the program it runs.
    #[test]
    fn test_wrapper_options_end_at_the_first_operand() {
        assert_left_as_written(&[
            "timeout 300 -s KILL git status",
            "timeout 300 -- cargo test",
        ]);
        assert_eq!(
            rewrite_command_no_prefixes("timeout -s KILL 5 cargo test", &[]),
            Some("timeout -s KILL 5 rtk cargo test".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("timeout -vk 5 300 cargo test", &[]),
            Some("timeout -vk 5 300 rtk cargo test".into())
        );
    }

    /// A user prefix is tried at the start of every layer whose own command
    /// has no rewrite, not only behind `uv run`.
    #[test]
    fn test_a_user_prefix_is_tried_at_every_layer() {
        assert_eq!(
            super::rewrite_command("env -i git status", &[], &["env -i".to_string()]),
            Some("env -i rtk git status".into())
        );
        assert_eq!(
            super::rewrite_command(
                "nice -n 19 ionice git status",
                &[],
                &["nice -n 19 ionice".to_string()]
            ),
            Some("nice -n 19 ionice rtk git status".into())
        );
        let frozen = vec!["uv run --frozen".to_string()];
        assert_eq!(
            super::rewrite_command("uv run --frozen pytest", &["pytest".to_string()], &frozen),
            None
        );
        assert_eq!(
            super::rewrite_command(
                "uv run --frozen git status",
                &["pytest".to_string()],
                &frozen
            ),
            Some("uv run --frozen rtk git status".into())
        );
    }

    /// A prefix that would end inside the words of a built-in layer it covers
    /// is skipped, so `rtk` never lands inside a wrapper's own grammar.
    #[test]
    fn test_a_prefix_ending_inside_a_layer_is_skipped() {
        for (cmd, prefix) in [
            ("nice -5 xyz git status", "nice"),
            ("nice timeout 5 xyz git status", "nice timeout"),
        ] {
            assert_eq!(
                super::rewrite_command(cmd, &[], &[prefix.to_string()]),
                None,
                "{cmd:?}"
            );
        }
    }

    #[test]
    fn test_a_prefix_matches_whole_words_written_as_configured() {
        let prefixes = vec!["myjail run".to_string()];
        for (cmd, expected) in [
            ("myjail run git status", Some("myjail run rtk git status")),
            ("myjail runs git status", None),
            ("myjail run\u{a0}git status", None),
            ("myjail  run git status", None),
        ] {
            assert_eq!(
                super::rewrite_command(cmd, &[], &prefixes),
                expected.map(String::from),
                "{cmd:?}"
            );
        }
    }

    /// What follows a user prefix may be an assignment, and is no place where
    /// a pipeline starts.
    #[test]
    fn test_a_user_prefix_keeps_the_simple_command_start() {
        let prefixes = vec!["sudo".to_string()];
        for (cmd, expected) in [
            ("sudo A=1 git status", "sudo A=1 rtk git status"),
            ("sudo A=1 B=2 git status", "sudo A=1 B=2 rtk git status"),
            ("sudo git status", "sudo rtk git status"),
            ("A=1 sudo B=2 git status", "A=1 sudo B=2 rtk git status"),
            ("git log | sudo A=1 grep x", "git log | sudo A=1 rtk grep x"),
            (
                "timeout 5 sudo A=1 git status",
                "timeout 5 sudo A=1 rtk git status",
            ),
            ("sudo time -v git status", "sudo time -v rtk git status"),
        ] {
            assert_eq!(
                super::rewrite_command(cmd, &[], &prefixes).as_deref(),
                Some(expected),
                "{cmd:?}"
            );
        }
    }

    // --- `exclude_commands` behind the layers under `uv run` ---

    /// Exclusion is decided before the context gates, so an excluded command
    /// is excluded wherever it sits.
    #[test]
    fn test_decide_answers_excluded_in_every_context() {
        let excluded = compile_exclude_patterns(&["pytest".to_string()]);
        let text = "pytest -q";
        let tokens = tokenize(text);
        let words = words(text, &tokens);
        let line = Line {
            text,
            words: &words,
            tokens: &tokens,
        };
        for context in [
            RewriteContext::Normal,
            RewriteContext::PipelineFinal,
            RewriteContext::PipelineProducer,
        ] {
            assert_eq!(
                decide(&line, 0, &excluded, &[], context, 0),
                Some(Decision::Excluded)
            );
        }
        assert!(matches!(
            decide(&line, 0, &[], &[], RewriteContext::Normal, 0),
            Some(Decision::Rewrite(_))
        ));
    }

    /// `uv run`'s fall-through to its own rule reads what it wraps with the
    /// rewrite's own walk, so no layer hides an excluded command from it.
    #[test]
    fn test_uv_run_fallthrough_reads_through_every_layer_for_exclusion() {
        let excluded = vec!["pytest".to_string()];
        let nested = format!("{}pytest", "uv run ".repeat(11));
        for input in [
            "uv run pytest",
            "uv run timeout 5 pytest",
            "uv run noglob pytest",
            "uv run command pytest",
            "uv run /usr/bin/pytest",
            "uv run uv run pytest",
            "uv run time pytest",
            "uv run nice pytest",
            "python -m pytest",
            "uv run python -m pytest",
            "uv run nice python -m pytest",
            "uv run timeout 5 python -m pytest",
            "uv run env python -m pytest",
            "uv run --with x pytest",
            "uv run --with x python -m pytest",
            "uv run --frozen pytest",
            "uv run -- pytest",
            "uv run -- python -m pytest",
            nested.as_str(),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(input, &excluded),
                None,
                "{input}"
            );
        }
        for (input, prefix) in [
            ("uv run x pytest", "x"),
            ("uv run nice -n 19 ionice pytest", "nice -n 19 ionice"),
        ] {
            assert_eq!(
                super::rewrite_command(input, &excluded, &[prefix.to_string()]),
                None,
                "{input}"
            );
        }
        for (input, expected) in [
            ("uv run -- cargo test", "rtk uv run -- cargo test"),
            (
                "uv run timeout 5 cargo test",
                "uv run timeout 5 rtk cargo test",
            ),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(input, &excluded).as_deref(),
                Some(expected),
                "{input}"
            );
        }
        // Under any exclusion, an option the walk cannot read past leaves the
        // command behind it unread, and the wrapper is not matched whole.
        for input in ["uv run --with x pytest", "uv run --frozen ruff check"] {
            assert_eq!(
                rewrite_command_no_prefixes(input, &["git".to_string()]),
                None,
                "{input}"
            );
        }
        // Without exclusions the wrapper is matched whole, or its command is.
        assert_eq!(
            rewrite_command_no_prefixes("uv run python -m pytest", &[]),
            Some("uv run rtk pytest".into())
        );
        for cmd in [
            "uv run -- pytest",
            "uv run --with x pytest",
            "uv run --with x python -m pytest",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]),
                Some(format!("rtk {cmd}")),
                "{cmd:?}"
            );
        }
        assert!(
            super::rewrite_command(
                "uv run nice -n 19 ionice pytest",
                &[],
                &["nice -n 19 ionice".to_string()]
            )
            .is_some()
        );
    }

    /// The command `uv run` wraps is excluded as bash runs its words, their
    /// quotes and escapes removed, as much as when it is written plain.
    #[test]
    fn test_uv_run_fallthrough_reads_an_excluded_command_as_bash_runs_it() {
        let excluded = vec!["pytest".to_string()];
        for input in [
            "uv run 'pytest'",
            "uv run \"pytest\" -x",
            "uv run p\"ytest\" -x",
            "uv run \\pytest",
            "uv run '/usr/bin/pytest'",
            "uv run timeout 5 'pytest'",
            "uv run env A=1 \\pytest",
            "uv run -- p'ytest'",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(input, &excluded),
                None,
                "{input}"
            );
            assert_eq!(
                rewrite_command_no_prefixes(input, &[]),
                Some(format!("rtk {input}")),
                "{input}"
            );
        }
        assert_eq!(
            rewrite_command_no_prefixes("uv run 'pytestx'", &excluded).as_deref(),
            Some("rtk uv run 'pytestx'")
        );
        // A program named like an assignment is read as `decide` reads it,
        // which matches no exclusion against it.
        assert_eq!(
            rewrite_command_no_prefixes("uv run uv run FOO=1 make", &["^[^a-z]".to_string()])
                .as_deref(),
            Some("rtk uv run uv run FOO=1 make")
        );
    }

    /// An exclusion reads the command on the words bash runs, up to where it
    /// ends: a redirection behind it is no part of it, and a quoted path is
    /// one word, whose basename is the program's name.
    #[test]
    fn test_exclusion_reads_the_words_up_to_the_redirections() {
        for (pattern, input, unexcluded) in [
            (
                "^pytest$",
                "uv run 'pytest' 2>&1",
                "rtk uv run 'pytest' 2>&1",
            ),
            ("^pytest$", "uv run pytest 2>&1", "uv run rtk pytest 2>&1"),
            (
                "^pytest$",
                "uv run timeout 5 'pytest' 2>&1",
                "rtk uv run timeout 5 'pytest' 2>&1",
            ),
            (
                "pytest",
                "uv run timeout 5 'pytest' 2>&1",
                "rtk uv run timeout 5 'pytest' 2>&1",
            ),
            (
                "pytest",
                "uv run '/opt/my tools/pytest' -x",
                "rtk uv run '/opt/my tools/pytest' -x",
            ),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(input, &[pattern.to_string()]),
                None,
                "{input} under {pattern}"
            );
            assert_eq!(
                rewrite_command_no_prefixes(input, &[]).as_deref(),
                Some(unexcluded),
                "{input}"
            );
        }
        assert_eq!(
            rewrite_command_no_prefixes("uv run '/opt/my tools/pytest' -x", &["^pytest$".into()])
                .as_deref(),
            Some("rtk uv run '/opt/my tools/pytest' -x")
        );
    }

    #[test]
    fn test_exclusion_reads_a_wrapper_head_by_the_name_it_runs() {
        for cmd in [
            "uv run env pytest",
            "uv run 'env' pytest",
            "uv run \\env pytest",
            "uv run 'command' pytest",
            "uv run \"noglob\" pytest",
            "uv run 'exec' pytest",
            "uv run 'uv' run pytest",
            "uv run \\uv\trun pytest",
            "timeout 5 'env' pytest -x",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &["pytest".into()]),
                None,
                "{cmd}"
            );
        }
    }

    #[test]
    fn test_a_path_spelled_wrapper_head_leaves_the_line_as_written() {
        for head in [
            "/usr/bin/env",
            "/usr/bin/command",
            "/usr/bin/exec",
            "/usr/bin/noglob",
            "'/usr/bin/env'",
            "/usr/bin/uv run",
        ] {
            for cmd in [
                format!("{head} git status"),
                format!("{head} pytest"),
                format!("timeout 5 {head} pytest -x"),
            ] {
                assert_eq!(rewrite_command_no_prefixes(&cmd, &[]), None, "{cmd}");
            }
            // `uv run` has its own rule, so it is refused only for what it
            // hides from an exclusion.
            for cmd in [
                format!("{head} pytest"),
                format!("timeout 5 {head} pytest -x"),
                format!("uv run {head} pytest"),
            ] {
                assert_eq!(
                    rewrite_command_no_prefixes(&cmd, &["pytest".into()]),
                    None,
                    "{cmd}"
                );
            }
        }
    }

    #[test]
    fn test_only_a_path_spelled_uv_run_is_refused_behind_uv_run() {
        let excluded = ["pytest".to_string()];
        // A `uv` spelled by a path, followed by anything but `run`, is another
        // program: the `uv run` that heads the command is matched whole.
        for (cmd, want) in [
            (
                "uv run /usr/bin/uv pip list",
                "rtk uv run /usr/bin/uv pip list",
            ),
            ("uv run ./uv pip list", "rtk uv run ./uv pip list"),
            ("uv run git status", "uv run rtk git status"),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &excluded).as_deref(),
                Some(want),
                "{cmd}"
            );
        }
        for cmd in [
            "uv run /usr/bin/uv run pytest",
            "uv run /usr/bin/env xyz",
            "uv run /usr/bin/uv  run git status",
            "uv run /usr/bin/uv\trun git status",
        ] {
            assert_eq!(rewrite_command_no_prefixes(cmd, &excluded), None, "{cmd}");
        }
    }

    #[test]
    fn test_exclusion_reads_a_tab_after_the_tool() {
        assert_eq!(
            rewrite_command_no_prefixes("npx playwright\ttest", &["^playwright test".into()]),
            None
        );
    }

    #[test]
    fn test_exclusion_reads_the_basename_of_a_plain_first_word_only() {
        assert_eq!(
            rewrite_command_no_prefixes("/usr/bin/pytest -x", &["^pytest -x".into()]),
            None
        );
        // The cut inside the quotes would read `tools/pytest' -x`, which this
        // pattern matches; the command is excluded or not by its words alone.
        let cmd = "'/opt/my tools/pytest' -x";
        assert_eq!(
            rewrite_command_no_prefixes(cmd, &["^tools/pytest".into()]),
            rewrite_command_no_prefixes(cmd, &[]),
        );
    }

    /// A word that holds a blank is one word: `'pytest x'` runs a program
    /// named `pytest x`, which no pattern naming `pytest` covers.
    #[test]
    fn test_exclusion_never_splits_a_word() {
        for pattern in ["pytest", "^pytest$", "^pytest( |$)", "^pytest x"] {
            assert_eq!(
                rewrite_command_no_prefixes("uv run 'pytest x'", &[pattern.to_string()]).as_deref(),
                Some("rtk uv run 'pytest x'"),
                "{pattern}"
            );
        }
        assert_eq!(
            rewrite_command_no_prefixes("uv run 'pytest x'", &[r"^pytest\\ x$".into()]),
            None
        );
    }

    #[test]
    fn test_spell_words_escapes_only_a_blank_inside_a_word() {
        for (words, expected) in [
            (&["pytest", "-x"][..], "pytest -x"),
            (&["pytest x"][..], r"pytest\ x"),
            (&["a\tb"][..], "a\\\tb"),
            (&["\u{b}a b", "it's"][..], "\u{b}a\\ b it's"),
            (&[][..], ""),
        ] {
            assert_eq!(spell_words(words.iter().copied()), expected, "{words:?}");
        }
    }

    #[test]
    fn test_exclusion_reads_the_tool_off_the_words_bash_runs() {
        for cmd in [
            "npx playwright test",
            "npx \"playwright\" test",
            "npx 'playwright' test",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &["playwright".into()]),
                None,
                "{cmd}"
            );
        }
        assert_eq!(
            rewrite_command_no_prefixes("pytest ''", &["^pytest$".into()]),
            Some("rtk pytest ''".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("pytest", &["^pytest$".into()]),
            None
        );
    }

    #[test]
    fn test_exclusion_matches_the_command_as_typed_and_as_run() {
        for (cmd, pattern) in [
            ("git log --format=\"%H\"", "^git log --format=\"%H\""),
            ("git commit -m 'wip'", "^git commit -m 'wip'"),
            ("grep -r \"a b\" .", "^grep -r \"a b\""),
            ("git log --format=\"%H\"", "^git log --format=%H"),
            ("git commit -m 'wip'", "^git commit -m wip"),
            ("grep -r \"a b\" .", "^grep -r a\\\\ b"),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[pattern.into()]),
                None,
                "{cmd} {pattern}"
            );
        }
        assert_eq!(
            rewrite_command_no_prefixes(
                "git log --format=\"%H\"",
                &["^git log --format=%h".into()]
            ),
            Some("rtk git log --format=\"%H\"".into())
        );
    }

    #[test]
    fn test_exclusion_holds_behind_a_wrapper_written_quoted() {
        for cmd in [
            "'timeout' 5 pytest",
            "\\timeout 5 pytest",
            "\"nice\" pytest",
            "uv  run pytest",
            "uv\trun timeout 5 pytest",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &["pytest".into()]),
                None,
                "{cmd}"
            );
        }
    }

    #[test]
    fn test_uv_run_fallthrough_refuses_what_it_wraps_as_written() {
        assert_eq!(
            rewrite_command_no_prefixes("uv run env", &["env".to_string()]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("uv run env", &[]),
            Some("rtk uv run env".into())
        );
        let excluded = vec!["uv run xyz".to_string()];
        for input in ["uv run uv run xyz", "uv run env uv run xyz"] {
            assert_eq!(
                rewrite_command_no_prefixes(input, &excluded),
                None,
                "{input}"
            );
        }
        assert_eq!(
            rewrite_command_no_prefixes("uv run uv run xyz", &[]),
            Some("uv run rtk uv run xyz".into())
        );
    }

    /// Layers deeper than the walk follows hide the command, which counts as
    /// excluded.
    #[test]
    fn test_uv_run_fallthrough_refuses_what_it_cannot_see_the_end_of() {
        let deep = format!("uv run {}pytest", "nice ".repeat(11));
        assert_eq!(
            rewrite_command_no_prefixes(&deep, &["pytest".to_string()]),
            None
        );
        let chain = format!("{}git status", "uv run ".repeat(12));
        assert_eq!(
            rewrite_command_no_prefixes(&chain, &["^git status".to_string()]),
            None
        );
        assert!(rewrite_command_no_prefixes(&deep, &[]).is_some());
    }

    /// A `NAME=value` word right behind `uv run` is a program's name, and the
    /// fall-through refuses it; `env` is a program, and falls through.
    #[test]
    fn test_uv_run_fallthrough_refuses_a_bare_assignment_or_rtk_disabled() {
        assert_left_as_written(&[
            "uv run A=1 pytest",
            "uv run RTK_DISABLED=1 git status",
            "uv run RTK_DISABLED=1 python x.py",
            "uv run env RTK_DISABLED=1 git status",
            "uv run timeout 5 env RTK_DISABLED=1 pytest",
            "uv run nice env RTK_DISABLED=1 pytest",
            "uv run env A=1 RTK_DISABLED=1 x",
        ]);
        assert_rewrites_to(&[
            ("uv run env python x.py", "rtk uv run env python x.py"),
            ("uv run env -i python x.py", "rtk uv run env -i python x.py"),
            ("uv run env", "rtk uv run env"),
        ]);
        assert!(refused_on_disabled(
            "uv run timeout 5 env RTK_DISABLED=1 pytest"
        ));
        assert!(refused_on_disabled("uv run env RTK_DISABLED=1 git status"));
        assert!(!refused_on_disabled("uv run nice RTK_DISABLED=1 pytest"));
        assert!(!refused_on_disabled("uv run RTK_DISABLED=1 git status"));
        let excluded = compile_exclude_patterns(&["pytest".to_string()]);
        assert!(
            rewrite_line("uv run timeout 5 env RTK_DISABLED=1 pytest", &excluded, &[]).disabled
        );
    }

    // --- `RTK_DISABLED=` by assignment name ---

    #[test]
    fn test_rtk_disabled_is_matched_by_assignment_name() {
        for (cmd, expected) in [
            (
                "XRTK_DISABLED=1 git status",
                "XRTK_DISABLED=1 rtk git status",
            ),
            (
                "NOTE='set RTK_DISABLED=1 x' git status",
                "NOTE='set RTK_DISABLED=1 x' rtk git status",
            ),
            (
                "MSG='RTK_DISABLED=1' git status",
                "MSG='RTK_DISABLED=1' rtk git status",
            ),
            (
                "env MSG=RTK_DISABLED=1 git status",
                "env MSG=RTK_DISABLED=1 rtk git status",
            ),
            (
                "RTK_DISABLED=1; git status",
                "RTK_DISABLED=1; rtk git status",
            ),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(cmd, &[]).as_deref(),
                Some(expected),
                "{cmd:?}"
            );
            assert!(!refused_on_disabled(cmd), "{cmd:?}");
        }
    }

    #[test]
    fn test_the_append_form_is_a_bypass_only_as_a_shell_assignment() {
        for cmd in [
            "RTK_DISABLED+=1 git status",
            "A=1 RTK_DISABLED+=1 git status",
            "RTK_DISABLED+=1 env A=1 git status",
            "env RTK_DISABLED=1 git status",
        ] {
            assert!(refused_on_disabled(cmd), "{cmd:?}");
        }
        for cmd in [
            "env RTK_DISABLED+=1 git status",
            "A=1 env RTK_DISABLED+=1 git status",
            "timeout 5 env RTK_DISABLED+=1 git status",
        ] {
            assert!(!refused_on_disabled(cmd), "{cmd:?}");
        }
        assert_eq!(
            rewrite_command_no_prefixes("env RTK_DISABLED+=1 git status", &[]),
            Some("env RTK_DISABLED+=1 rtk git status".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("RTK_DISABLED+=1 git status", &[]),
            None
        );
    }

    /// The warning follows the walk's stop: a retry behind a user prefix that
    /// stops at the marker refuses on it, and one that stops there and loses
    /// to a retry that decides draws none.
    #[test]
    fn test_a_retry_that_stops_at_the_marker_refuses_on_it() {
        let prefixes =
            normalize_transparent_prefixes(&["nohup".to_string(), "docker exec c".to_string()]);
        for cmd in [
            "nohup RTK_DISABLED=1 git status",
            "docker exec c RTK_DISABLED=1 git status",
        ] {
            let answer = rewrite_line(cmd, &[], &prefixes);
            assert_eq!(answer.text, None, "{cmd}");
            assert!(answer.disabled, "{cmd}");
        }
        let prefixes = normalize_transparent_prefixes(&[
            "timeout 5 nice -n 19 RTK_DISABLED=1".to_string(),
            "nice -n 19".to_string(),
        ]);
        let answer = rewrite_line(
            "timeout 5 nice -n 19 RTK_DISABLED=1 git status",
            &[],
            &prefixes,
        );
        assert_eq!(
            answer.text.as_deref(),
            Some("timeout 5 nice -n 19 RTK_DISABLED=1 rtk git status")
        );
        assert!(!answer.disabled);
    }

    // --- A subshell's closing `)` ---

    #[test]
    fn test_a_word_after_a_subshell_is_left_as_written() {
        assert_left_as_written(&[
            "(true)git status",
            "(true) git status",
            "( (true)git status )",
            "( (true) git status )",
        ]);
        assert_rewrites_to(&[
            ("( git status )word", "( rtk git status )word"),
            ("( (git status) )", "( (rtk git status) )"),
            ("(true) >f; git status", "(true) >f; rtk git status"),
            ("(true) && git status", "(true) && rtk git status"),
            (
                "case x in a) git status;; esac",
                "case x in a) rtk git status;; esac",
            ),
            (
                "case x in a)git status;; esac",
                "case x in a)rtk git status;; esac",
            ),
        ]);
    }

    // --- quoted shell wrapper tests ---

    #[test]
    fn test_shell_wrapper_rewrites_bash_command_string() {
        assert_eq!(
            rewrite_command_no_prefixes(r#"bash -c "head foo && grep -R bar .""#, &[]),
            Some(r#"bash -c "rtk read foo --head-lines 10 && rtk grep -R bar .""#.into())
        );
    }

    #[test]
    fn test_shell_wrapper_rewrites_fish_portable_command_string() {
        assert_eq!(
            rewrite_command_no_prefixes("fish -c 'git status; cargo test'", &[]),
            Some("fish -c 'rtk git status; rtk cargo test'".into())
        );
    }

    #[test]
    fn test_shell_wrapper_defers_fish_specific_scripts() {
        // `(cmd)` is substitution and `and`/`if`/`end` are control flow in the
        // script's own shell, so the wrapper hands them back untouched.
        for command in [
            "fish -c 'git status; and cargo test'",
            "fish -c 'git status (pwd)'",
            "fish -c 'if test -d src; git status; end'",
            "fish -c 'not git status'",
            "fish -c 'git status &| cargo test'",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]),
                None,
                "fish-specific script must pass through: {command:?}"
            );
        }
    }

    #[test]
    fn test_fish_rules_do_not_reach_bash_commands() {
        // The same shapes outside a fish wrapper are ordinary bash, and stay
        // rewritable: a subshell, a keyword block, and both inside a POSIX
        // wrapper's script.
        for (command, expected) in [
            (
                "git log -20 && (cd www && npm test)",
                "rtk git log -20 && (cd www && npm test)",
            ),
            ("(cd sub && git status)", "(cd sub && rtk git status)"),
            (
                "git status; if true; then echo x; fi",
                "rtk git status; if true; then echo x; fi",
            ),
            (
                // In bash `and` is just a command name, so only `git status`
                // rewrites — but the script is still attested and rewritten.
                "bash -c 'git status; and cargo test'",
                "bash -c 'rtk git status; and cargo test'",
            ),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]),
                Some(expected.into()),
                "bash command must still rewrite: {command:?}"
            );
        }
    }

    #[test]
    fn test_shell_wrapper_preserves_path_quotes_and_suffix_arguments() {
        assert_eq!(
            rewrite_command_no_prefixes("/bin/bash -c 'git status' command-name 'a b'", &[]),
            Some("/bin/bash -c 'rtk git status' command-name 'a b'".into())
        );
    }

    #[test]
    fn test_shell_wrapper_supports_sh_zsh_and_horizontal_spacing() {
        assert_eq!(
            rewrite_command_no_prefixes("sh\t-c\t'git status'\tname", &[]),
            Some("sh\t-c\t'rtk git status'\tname".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("zsh -c 'cargo test'", &[]),
            Some("zsh -c 'rtk cargo test'".into())
        );
    }

    #[test]
    fn test_shell_wrapper_rewrites_inside_outer_compound_command() {
        assert_eq!(
            rewrite_command_no_prefixes(r#"bash -c "git status && cargo test" || git status"#, &[]),
            Some(r#"bash -c "rtk git status && rtk cargo test" || rtk git status"#.into())
        );
    }

    #[test]
    fn test_shell_wrapper_applies_inner_exclusions() {
        let excluded = vec!["git".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("bash -c 'git status; cargo test'", &excluded),
            Some("bash -c 'git status; rtk cargo test'".into())
        );
    }

    #[test]
    fn test_shell_wrapper_preserves_fd_redirect() {
        assert_eq!(
            rewrite_command_no_prefixes("bash -c 'git status' 2>&1", &[]),
            Some("bash -c 'rtk git status' 2>&1".into())
        );
    }

    #[test]
    fn test_shell_wrapper_rejects_unsafe_or_unsupported_scripts() {
        for command in [
            "bash -c 'git status $(whoami)'",
            "bash -c 'git status > /tmp/out'",
            "bash -c 'git status\ncargo test'",
            "fish -c 'git status; and cargo test'",
            "bash -lc 'git status'",
            r#"bash -c "git status $HOME""#,
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]),
                None,
                "unsafe or unsupported wrapper must pass through: {command:?}"
            );
        }
    }

    #[test]
    fn test_shell_wrapper_rewrites_behind_a_strippable_prefix() {
        assert_eq!(
            rewrite_command_no_prefixes("command bash -c 'git status'", &[]),
            Some("command bash -c 'rtk git status'".into())
        );
    }

    #[test]
    fn test_shell_wrapper_behind_sudo_is_not_rewritten() {
        // The inner `rtk` would run as root, where it is off secure_path — the
        // same reason a bare `sudo docker ps` is left alone. See #146.
        assert_eq!(
            rewrite_command_no_prefixes("sudo bash -c 'git status'", &[]),
            None
        );
    }

    #[test]
    fn test_shell_wrapper_rewrites_behind_a_transparent_prefix() {
        let prefixes = vec!["direnv exec .".to_string(), "devenv shell --".to_string()];
        assert_eq!(
            super::rewrite_command("direnv exec . bash -c 'git status'", &[], &prefixes),
            Some("direnv exec . bash -c 'rtk git status'".into())
        );
        assert_eq!(
            super::rewrite_command(
                "devenv shell -- bash -c 'cargo test; git status'",
                &[],
                &prefixes
            ),
            Some("devenv shell -- bash -c 'rtk cargo test; rtk git status'".into())
        );
    }

    #[test]
    fn test_shell_wrapper_does_not_rewrite_nested_wrapper() {
        assert_eq!(
            rewrite_command_no_prefixes("bash -c 'bash -c \"git status\"'", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("bash -c 'git status && bash -c \"cargo test\"'", &[]),
            Some("bash -c 'rtk git status && bash -c \"cargo test\"'".into())
        );
    }
}
