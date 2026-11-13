# Discover — History Analysis & Command Rewrite

> Full rewrite pipeline diagram: [docs/contributing/TECHNICAL.md](../../docs/contributing/TECHNICAL.md#32-hook-interception-command-rewriting)

## What This Module Does

This module has two jobs:

1. **Rewrite commands** — Every LLM agent hook calls `rtk rewrite "git status"`. This module decides whether to rewrite it (`rtk git status`) or pass it through unchanged. This is the hot path — every command the LLM runs goes through here.

2. **Analyze history** — `rtk discover` scans past LLM sessions to find commands that *could have been* rewritten but weren't. Same classification logic, different consumer.

## How Command Rewriting Works

When a hook sends `cargo fmt --all && cargo test 2>&1 | tail -20`:

**Tokenization** — The lexer (`core/cmdline/lexer.rs`) turns the raw string into typed tokens. It's a single-pass state machine that understands shell quoting, escapes, redirects, and operators. This is critical because naive string splitting breaks on quoted content like `git commit -m "fix && update"`.

```
"cargo test 2>&1 && git status"
→ [Arg("cargo"), Arg("test"), Redirect("2>&1"), Operator("&&"), Arg("git"), Arg("status")]
```

**Compound splitting** — The rewrite engine walks the tokens, splitting on `Operator` (`&&`, `||`, `;`, and the `case` terminators `;;`, `;&`, `;;&`) and typed `Pipe` tokens (`|`, `|&`). For normal pipelines, intermediate stages stay raw. A final stage whose rule's `pipeline_safety` allows it (ordinary `grep` and `rg` invocations) is rewritten; search pattern-file forms (`-f`/`--file`) defer because they can consume pipeline stdin as configuration. The producer stage is rewritten when its rule's `pipeline_safety` allows it and every downstream stage is a display-only consumer (`cat`, `head`, non-following `tail`) with no file-target redirect (#3171). Stderr pipelines (`|&`) and pipelines containing opaque shell groups remain raw. A compound command whose parts are command lists and that a reserved word closes (those `ReservedWord::opens_command_lists` opens), when it is a pipeline's stage, with a pipe right before its opening word or right after its closing word and its redirections, writes its output into that pipe or reads its input from it, so every command in any of its lists is left as written; `lexer::read_nesting` finds those compounds, and in a block of lines one that a line opens and a later one closes spans the lines between. A pipeline inside one of its lists is read like any other.

**Quoted shell wrappers** — An exact `sh -c`, `bash -c`, `zsh -c` or `fish -c` segment whose script is one balanced quoted argument has that script rewritten in place, leaving the shell path, quote delimiters, spacing, suffix arguments and redirects byte-identical (`shell_wrapper.rs`). Recursion is capped at one level, so a wrapper inside a wrapper stays raw. A script carrying a newline, heredoc, `$((`, or any construct the lexer cannot attest defers unchanged. The wrapper names the shell, so the script is attested under *that* shell's grammar (`ShellDialect`): inside `fish -c`, `(cmd)` is substitution and `and`/`or`/`end` are control flow, and either one defers — while the same shapes in a host command string or a POSIX wrapper stay ordinary bash and keep rewriting.

**Per-segment rewriting** — The line is lexed once, into a `CompoundLex`, and each line of a block, segment and pipeline stage is a range of those tokens, from its first word to the end of its last: an escaped or quoted blank belongs to that word, so `head\ ` names the program `head␠`. A walk over a segment peels its transparent layers left to right on those same tokens: an env run (`FOO="bar baz"`), a built-in wrapper (`noglob`, `uv run`), a process wrapper (`timeout 5`), a user prefix. A user prefix is matched against whole words only: an entry that would end inside a word (`x 'a`) is refused, so the command after a prefix is always read from the same lex.

The command under the layers is then decided on. Its trailing redirects (`2>&1`, `>/dev/null`) are left out of the match. `head -20 file` and `tail -n 5 file` short-circuit to `rtk read file --head-lines 20` and `rtk read file --tail-lines 5`, because generic prefix replacement would produce `rtk read -20 file` (wrong flag position). Anything else is classified: env prefixes looked past, paths normalized (`/usr/bin/grep` → `grep`), git global opts stripped (`git -C /tmp` → `git`), then matched against the regex patterns from `rules.rs`, and the matching rule's prefix becomes `rtk <cmd>`.

Each decision is one edit against the line (`core/cmdline/edit.rs`): one renames the decided command's span, and another puts `rtk ` in front of it. Every other byte is kept as written, so the layers, the redirects, the operators and the blanks between them come out as the author wrote them.

**Guards along the way:**
- `RTK_DISABLED=1` (or `RTK_DISABLED+=1`) in the assignment run → skip rewrite and warn (see [The RTK_DISABLED Warning](#the-rtk_disabled-warning)); an assignment statement such as `RTK_DISABLED=1; git status` does not skip the following command
- `gh` with `--json`/`--jq`/`--template` → skip (structured output, rtk would corrupt it)
- `cat` with flags other than `-n` → skip (different semantics than `rtk read`)
- `cat`/`head`/`tail` with `>` or `>>` → skip (write operation, not a read)
- Command in `hooks.exclude_commands` config → skip

**Result**: `rtk cargo fmt --all && rtk cargo test 2>&1 | tail -20`. Bash handles the `&&` and `|` at execution time — each `rtk` invocation is a separate process.

## Shell Lexer

Command segmentation, word splitting and quote scanning live in `core/cmdline/lexer.rs`; see [core/README.md](../core/README.md#shell-lexer-cmdlinelexerrs) for what it provides and who uses it.

## How History Analysis Works

`rtk discover` reads Claude Code JSONL session files. Each file contains `tool_use`/`tool_result` pairs for every command the LLM ran. The module:

1. Extracts commands from the JSONL (via `SessionProvider` trait — currently only Claude Code)
2. Splits a call into commands where the rewrite does: they are the rewrite's own segments, cut by the same walk over the same `CompoundLex` and reading (`chain_parts`, `cut_line`), every stage of a pipeline included. A `[[ ]]` expression, an arithmetic command and a `case` pattern hold no command of their own, nor do a group's own words (`do`, `done`, `fi`, `}`) or the redirects after a group's closing word or a subshell's `)`, which belong to the commands inside it. A stage after a pipe reads it, whatever stands in front of the pipe, and so does every command of a group that stage opens. A comment alone is no command, so a call of comments counts none. A backquote holds a command of its own as `$( )` does, so nothing in one is a boundary. A multi-line call is read line by line as the rewrite reads it (a line is a command, a trailing operator joins the next line, a blank or comment-only line is none, and the `\r` of a CRLF stays the last byte of its line); a block the rewrite refuses to read that way, a multi-line call that cannot be joined, and a heredoc or `$((` call stay one text, as the rewrite leaves them. Known limit: the lines of a refused block, such as one with a subshell or a loop spread over lines, are not counted one by one
3. Reads each command with the decision the rewrite makes about it (`read_call`, `PartRead`): `decide_segment` is the one procedure, the walk of the layers, the command it stops at and the search for a fall-through behind them, under the same `exclude_commands` and `transparent_prefixes`, and the report reads the word it settles at, for a command the rewrite never visits too. So `timeout 30 cargo test` is `cargo test`, `time cargo test` is `cargo test`, `FOO=1 rtk git status` runs rtk, `nice -n 19 ionice git status` under that transparent prefix is `git status`, and a routable wrapper the search matched whole (`uv run python x.py`) is the wrapper's. Where nothing settles (no rule, the command excluded, a bypass refused) the command is the one the walk the decision ended in stops at: the first walk's, or the one behind a user prefix that the search read, when it found a command (`nice -n 19 ionice frobnicate x` under that prefix is `frobnicate x`). Where that is no command (an option, a redirect, grammar, or an assignment behind a wrapper: `env -i git status`, `command -v cargo`, `exec >log 2>&1`, `timeout 5 [[ -f x ]]` runs a program named `[[`) it is the last layer's, which keeps the call in the tables as written, unless that layer is a reserved word (`time -f %e cargo test`, `if -v cargo`): bash's grammar, which has no row. Assignments alone run nothing, and a walk at its depth limit files the whole part. Its row name, classification against the rules, output share and whether it runs rtk all come from that command. A command is then asked of the rewrite, which runs once over the lex the commands were cut from, and it is reached when one of its edits falls in it. One the rewrite passes over, such as `tail` after a pipe, is not counted as a saving the hook takes, and the estimate of whether the hook covers a command is that the rewrite reaches it and the permission checks of the whole line leave the hook free to rewrite. A command the rewrite refuses at an `RTK_DISABLED=` run, in its walk or in a search for a fall-through (the report's bypass bucket), is a bypass. The decision is then read with the run read past: its row name and classification are those of the command it would run without the bypass, and a bypass needs a rule, so one the rewrite takes without a row (`RTK_DISABLED=1 stat f`) is left out of the report. It is asked of the rewrite a second time: the rewrite runs once more over the same lex with every such run read past by the walk, and the command would have been covered without the bypass when an edit then falls in it, in its own place in the call. One the rewrite does not read through (`sudo` unless the user declares it transparent) has no run to read past, so it is not a bypass and is the command it is written as. rtk does not read `RTK_DISABLED`, so a bypass in front of rtk is none. Which stage of a pipeline the rewrite takes is still decided on the stages as written, so a consumer that carries a bypass of its own keeps the producer raw in that second rewrite, as it does in the hook's. A bypassed command that is not counted as a bypass is judged like the same command without the assignment: the rewrite's answer for it without the bypass decides whether it is a missed saving, an opportunity or a dropped consumer, as for the plain command. The run is read as the words that are left once its `RTK_DISABLED` ones are taken out: none when it held no others, so `RTK_DISABLED=1 time -f %e cargo test` reads `time` where the walk stood in front of the run, as the reserved word, and an ordinary assignment layer when it did (`FOO=1 RTK_DISABLED=1 time …`). A call with no such run is rewritten once. The hook leaves a line it cannot attest alone (a substitution, a redirect that names a file), so none of its commands is reached and they are opportunities, as is a consumer the rewrite would take there, unless a measured `hook_decisions` row records that the hook that ran rewrote the line. `rtk session` counts a command as adopted where it runs rtk (not `rtk bypass`), or where it has a rule and the rewrite reaches it on a line the hook can attest, read as discover reads it, under the same configuration: a ruled command the rewrite declines, a raw pipe producer included, is not counted
4. Aggregates results: which commands could have been rewritten, estimated token savings, adoption rate. A call has one measured output, which its commands share by category average, marked estimated; a call of one command takes it whole. A command with no rule weighs less than any category and one that runs rtk weighs the average of any command, so a quiet one (`echo`, `cd`) takes a small share and no row shows it. Known limit: the commands of a function body take a share like any other, although defining the function runs none of them

The classification logic is shared between discover and rewrite — same patterns, same rules, different consumers.

## Assignment Runs

`FOO=bar`, `FOO="bar baz"`, `FOO='bar baz'` and `FOO="he said \"hello\""` are words of the command's own lex, so the walk (next section) takes each whole, quoted value included. A run of them, with `env` words in any mix (`A="x y" B=1 env git status`), is one layer, because bash reads it as one environment for one command. A `NAME=value` word is an assignment only where a simple command starts: behind a wrapper that runs a program, it is that program's name, and the rewrite leaves the command as written. `sudo` is deliberately not a family, so sudo-prefixed commands stay unclassified and pass through unrewritten.

- Unquoted: `FOO=bar`
- Double-quoted with spaces: `FOO="bar baz"`
- Single-quoted: `FOO='bar baz'`
- Escaped quotes: `FOO="he said \"hello\""`
- An escaped blank or a `$'…'` string: `FOO=a\ b`, `FOO=$'a b'`
- Any name bash assigns (`foo=bar`, `foo+=x`)
- Chained: `A="x y" B=1 env git status`

`words()` reads array literals and `${...}` parameter expansions as word text, including their blanks. Command substitutions and backticks in assignment values are not peeled as rewrite layers when their word boundaries cannot be attested, so the rewriter does not split into their inner words. The permission gate still reads assignment words broadly for deny and ask rules.

The rewrite's walk peels the run as a layer, and the report reads the command after it. Only that command is edited, so the run stays exactly as written.

## Wrapper Families

The tables live in `discover/families/`, one file per family, each a plain data table with its own accept/reject test: `env.rs` (the `env` run word), `uv_run.rs`, `precommand.rs` (`noglob`, `command`, `builtin`, `exec`, `nocorrect`), `process.rs` (`timeout`, `time`, `nice`, `nohup`), `match_only.rs` (`stdbuf` and a bare `xargs`, which only the permission gate reads past) and `user.rs` (how a configured prefix is read). `ALL` lists the built-in families and is what the walker is handed for the rewrite; `MATCHING` is what it is handed for the permission gate's readings. Each family's `kind` is a `LayerKind` the rewrite reads back:

- `Assignments`, `ReservedWord`: the layers the walker finds from bash's own grammar, with no family of their own (`env` is a run word labelled `Assignments`).
- `Precommand`: a word that runs its argument as the command it names. It is no program on its own (`rtk exec date` fails), so a command behind it that has no rewrite leaves the whole command as written.
- `RoutableWrapper`: a wrapper the rules also match whole (`uv run`), so a command behind it with no rewrite of its own falls through to the wrapper's rule.
- `ProcessWrapper`: the command behind it keeps its process identity, so `rtk` goes inside: `timeout 300 cargo test` becomes `timeout 300 rtk cargo test`.
- `UserPrefix`: an entry of `transparent_prefixes`.

A family's `Form` picks the walker's tier it is tried in, never its place in `ALL`; within a tier the first match wins. To add a wrapper, declare its `Family` in a file of `families/`, give it an accept/reject test through `peel_text(.., ALL, ..)`, and list it in `ALL` and, unless it is a `RoutableWrapper`, in `MATCHING`, which the permission gate reads past (a test holds the two lists together): the walker changes for none of them. A process wrapper's options are read with its own `Grammar`, and its operands are counted (`timeout`'s duration). An option the grammar does not declare drops the rewrite, because an undeclared option may consume the following word and make the wrong token look like the command. Shell syntax before the command (a redirect, a subshell, a glob) does the same, because the wrapper's argv cannot be read off the token list. A wrapper that already has a literal `rtk` word among its own words is no layer, since it wraps a command that runs rtk.

`stdbuf` is deliberately not a wrapper the rewrite peels: it exists to make the
wrapped command emit output incrementally, and routing through rtk buffers that
output until the child exits, so rewriting it would remove the only reason to
type it. The permission gate reads past it all the same, and past a bare
`xargs` (`match_only.rs`), when it matches deny and ask rules
(`matching_readings`): recognising the command behind a prefix and rewriting
through it are separate decisions, and the first changes no output.

Wrapping also changes who receives a signal. `timeout 300 rtk cargo test`
signals rtk rather than cargo, so `core::stream` relays SIGINT/SIGTERM to the
child and lets the normal filter-and-print path finish. Without that relay a
killed run prints nothing at all, which is strictly worse than the unwrapped
command.

## The Walk

`Walk::run` peels a command's layers left to right over the words and tokens of its one lex. A `Line` is the command's text with its words and tokens, each layer is a `Layer` holding the index of its first word, the index of the first word after it, its kind and the `Position` the walk stands at behind it, and everything the rewrite does with a layer is a span of that text. At each step the walker's tiers are tried in order (assignments, reserved words, keywords, wrappers, user prefixes) and the built-in tiers win whenever they match, so a reserved word is never a user prefix's to claim.

The walk ends with a `Stop` that says why:

- `Command`: at the command word, which runs to the end of the line, or past every word.
- `Nothing`: at a layer with nothing after it, which is no more the command than a wrapper of one.
- `Disabled`: at an assignment run that sets `RTK_DISABLED` (by that exact name) with a command behind it, carrying the index of the run's first word. An assignment run with no command behind it (`RTK_DISABLED=1; git status`) is a statement of its own and disables nothing.
- `Depth`: `MAX_PREFIX_DEPTH` layers deep with the command unseen.

`decide` then answers for the command under the layers: `Keep` (it already runs rtk), `Rewrite(edit)`, or `Excluded` (it is one `exclude_commands` names, as written, without its absolute path, or as the tool a rule routes it to: `python -m pytest` is `pytest`). Exclusion is decided before anything that depends on the context, so an excluded command is excluded wherever it sits. A first word that is an assignment or an option (a flag a wrapper does not declare, or `--`) names no command and decides nothing. A word behind a subshell's closing `)` in the same simple command is no command either, and `rewrite_compound` leaves it as written; a `case` pattern's `)` is not one.

## Fall-through

When `decide` settles nothing about the command a walk ends at, `Search::fall_back` reads the layers again, innermost first, each at the position and depth where it is peeled. A user prefix that starts at the layer is tried first, whatever the layer's kind, except at a reserved word, which is bash's and no prefix takes: `transparent_prefixes = ["nice -n 19 ionice"]` rewrites `nice -n 19 ionice git status` although the command under `nice`'s own peel, `ionice git status`, has no rewrite. The prefix is the answer, its own walk is searched the same way, and the layer is not also matched whole. A prefix that ends inside the words of a layer it covers, or that leaves nothing behind it, is skipped. Every layer any walk produces is a candidate, and a `(word, depth)` reached a second time is skipped, which keeps a `uv run uv run ... uv run` chain linear in its depth.

When no prefix matches, only a `RoutableWrapper` layer may be matched whole by a rule, and only when `fallthrough_refused` allows it. It refuses when the word right behind `uv run` is an assignment (a program's name there, which a whole-string match would hand to `uv run` as its command), when a walk of what the wrapper wraps stops at `RTK_DISABLED=`, and, under `exclude_commands`, when the command it reaches is `Decision::Excluded` or out of sight (`uv run timeout 5 pytest` is refused as `uv run pytest` is). An option right behind the wrapper that leaves the command unread (`uv run --with x pytest`) keeps the wrapper from being matched whole under exclusions while a user prefix that starts there is tried; a `--` is read through. Any other layer runs its command without changing which program runs, so a command with no rewrite of its own leaves it as written.

## The RTK_DISABLED Warning

A walk that ends at `Stop::Disabled`, or a fall-through search that reaches one, marks the command as refused on `RTK_DISABLED=`. The warning follows the walk's own stop: it is printed when the command is refused, so a fall-through that wins over a walk that stopped there draws none, and a line whose other commands were rewritten also warns about the refused one. A quoted `sh|bash -c` script in which a command is refused this way (`Decision::Disabled`) warns where the first walk reaches it, and where a fall-through settles on its rewrite. Rewritten around the refused command, it settles the command; left as written, it settles nothing, so a wrapper's rule may still route the line whole (`uv run bash -c 'RTK_DISABLED=1 git status'` becomes `rtk uv run …`, and warns). A script reached only by a fall-through that settles nothing draws no warning, and one the rewrite does not read (a file redirect, a substitution, a wrapper inside the script) is not looked into. `rewrite_command` runs the rewrite inside `deferred::capture`, prints the `RTK_DISABLED` warning first, and then the warnings held during the rewrite (configuration problems such as a refused prefix, then filter-trust messages). `read_call` prints no `RTK_DISABLED` warning, as `rtk discover` asks the rewrite about commands from months of history.

## User Prefixes

`[hooks].transparent_prefixes` entries are configuration text, matched literally as words of the command they wrap: a prefix `foo bar` matches a command whose words start with `foo bar`, written with the same spacing, and ends where a word of the command ends. `normalize_transparent_prefixes` trims each entry with `trim_ifs` (bash splits words on space, tab and newline only, so a non-breaking space at either end stays), drops empty ones, orders the rest longest first so `docker exec mycontainer` wins over `docker`, and removes repeats. An entry that does not lex into whole words (`lexes_into_whole_words`: an unclosed quote or a trailing backslash) is refused, with a warning each time `rewrite_command` runs (`read_transparent_prefixes` returns the refusals; the rewrite alone prints them), because the quote it opens would run into the command after it and no command could be split where the entry claims to end. So is an entry that starts with a bash reserved word (`coproc`, `time`, `if`, ...), which bash reads as grammar where a command starts and never as a program's name. Behind a user prefix the walk stands at `AFTER_USER_PREFIX`: an assignment may follow, no pipeline starts.

## Adding a New Rewrite Rule

Add an entry to `rules.rs`. Each rule has:
- `pattern` — regex that matches the command (used by `RegexSet` for fast matching)
- `rtk_cmd` — the RTK command it maps to (e.g., `"rtk cargo"`)
- `rewrite_prefixes` — command prefixes to replace (e.g., `&["cargo"]`)
- `category`, `savings_pct` — metadata for discover reports
- `subcmd_savings`, `subcmd_status` — per-subcommand overrides

No other files need to change. The registry compiles the patterns at first use via `LazyLock`.
