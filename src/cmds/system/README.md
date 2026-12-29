# System and Generic Utilities

> Part of [`src/cmds/`](../README.md) — see also [docs/contributing/TECHNICAL.md](../../../docs/contributing/TECHNICAL.md)

## Specifics

- `read.rs` uses `core/filter` for language-aware code stripping (FilterLevel: none/minimal/aggressive)
- `search.rs` backs both `rtk grep` and `rtk rg`: it runs the invoked engine (never substituting one for the other) and groups its output, reading `core/config` for `limits.grep_max_results` and `limits.grep_max_per_file`. Format-altering flags (`-c`, `-l`, `-L`, `-o`, `-Z`) bypass RTK filtering and run raw, except a bare file list (`-l`, `-L`, `--files` with no other shape flag), whose shared directory prefix is folded into a `<prefix> (N files)` header under the `never_worse` guard.
- `ctest_cmd.rs` takes the run total from the first result line (covering `--stop-on-failure`, disabled tests, and forwarded suites) and validates both result lines and the summary against it, deduplicates retries by test number+name, folds wrapped result lines until their terminator, falls back to the raw `FAILED:` trailer for unparsed failures, keeps the error trailer behind an empty run, labels and caps failure details with tee recovery, and attributes diagnostics safely under `-j`; explicit verbose/show-only/help/version flags and dashboard modes bypass filtering, except `-T Test`, which prints ordinary test output and stays filtered.
- `local_llm.rs` (`rtk smart`) uses `core/filter` for heuristic file summarization
- `format_cmd.rs` is a cross-ecosystem dispatcher: auto-detects and routes to `prettier_cmd` or `ruff_cmd` (black is handled inline, not as a separate module)
- `summary.rs` executes argv directly before summarizing output. Shell-specific syntax requires `--shell <name> '<script>'`; it never guesses from `$SHELL`.
- `exec_boundary.rs` filters the command behind an exec boundary: `docker exec`, `docker compose exec`, `podman exec`, `kubectl exec … --`, `oc exec … --`, `ssh host cmd`, `nix shell|develop -c cmd` and `ansible … -a "cmd"`. It reads each outer CLI's flags through its own `arg_tokenizer` grammar, finds the inner argv, and when that is `find`/`fd` or `grep`/`rg` in their default output shape, runs the outer command unchanged and applies the `pipe_cmd` filter for it to the captured stdout. Nothing is injected on the far side, so rtk need not be installed there. It fails closed (streaming passthrough, or the TOML filter for `ssh`) on an undeclared flag, a TTY or detached session, a remote string with shell syntax, `kubectl exec` without `--`, `nix run`/`nix build`, and inner flags that change the output's shape (`find -printf`, `grep -c`). Injecting `rtk` past the boundary stays the opt-in `[hooks] transparent_prefixes`.
- `nix_cmd.rs` compacts `nix search`; its passthrough goes through `exec_boundary` so `nix shell|develop -c` is filtered.

## Cross-command

- `format_cmd` routes to `cmds/js/prettier_cmd` and `cmds/python/ruff_cmd`
- `exec_boundary` is called from `cmds/cloud/container` (docker, compose, kubectl and oc passthrough), `nix_cmd`, and the fallback in `lib.rs` (`ssh`, `podman`, `ansible`); it reads shapes through `find_cmd::prints_paths` and `search::prints_match_lines`
