# System and Generic Utilities

> Part of [`src/cmds/`](../README.md) — see also [docs/contributing/TECHNICAL.md](../../../docs/contributing/TECHNICAL.md)

## Specifics

- `read.rs` uses `core/filter` for language-aware code stripping (FilterLevel: none/minimal/aggressive)
- `search.rs` backs both `rtk grep` and `rtk rg`: it runs the invoked engine (never substituting one for the other) and groups its output, reading `core/config` for `limits.grep_max_results` and `limits.grep_max_per_file`. Format-altering flags (`-c`, `-l`, `-L`, `-o`, `-Z`) bypass RTK filtering and run raw, except a bare file list (`-l`, `-L`, `--files` with no other shape flag), whose shared directory prefix is folded into a `<prefix> (N files)` header under the `never_worse` guard.
- `ctest_cmd.rs` takes the run total from the first result line (covering `--stop-on-failure`, disabled tests, and forwarded suites) and validates both result lines and the summary against it, deduplicates retries by test number+name, folds wrapped result lines until their terminator, falls back to the raw `FAILED:` trailer for unparsed failures, keeps the error trailer behind an empty run, labels and caps failure details with tee recovery, and attributes diagnostics safely under `-j`; explicit verbose/show-only/help/version flags and dashboard modes bypass filtering, except `-T Test`, which prints ordinary test output and stays filtered.
- `local_llm.rs` (`rtk smart`) uses `core/filter` for heuristic file summarization
- `format_cmd.rs` is a cross-ecosystem dispatcher: auto-detects and routes to `prettier_cmd` or `ruff_cmd` (black is handled inline, not as a separate module)
- `summary.rs` executes argv directly before summarizing output. Shell-specific syntax requires `--shell <name> '<script>'`; it never guesses from `$SHELL`.

## Cross-command

- `format_cmd` routes to `cmds/js/prettier_cmd` and `cmds/python/ruff_cmd`

## Native fallbacks

When the requested executable is missing, RTK can list files, count text,
display a directory tree, or search UTF-8 files. Windows tree.com also uses
the native tree walker. An unsupported native option produces a diagnostic.

- `ls` groups explicit files first and labels directory listings for multiple
  operands. It supports the compact and long listings and hidden entries.
- `wc` counts lines, words, bytes and characters for files or piped input.
- `tree` accepts one root, hidden entries, directories only and positive depth limits.
- Grouped `grep` accepts literal patterns and `-r` for directories. Grouped
  `rg` supports Rust regular expressions and respects ignore files. Both support
  line numbers, case-insensitive matches, inversion and per-file match limits.
  Directory searches skip files containing NUL bytes or invalid UTF-8. Both
  commands report the number of files skipped for invalid UTF-8 on stderr
  when the count is nonzero. Naming either kind of file explicitly produces an error.
  Piped search, help and passthrough modes such as `--files` require the executable.
