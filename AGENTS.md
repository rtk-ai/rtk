# AGENTS.md — Coding Agent Guidelines for `rtk`

This repository welcomes AI-assisted contributions, provided they meet the same engineering bar as human PRs.
When working from an issue to a PR, follow **[docs/contributing/ISSUE_TO_PR.md](docs/contributing/ISSUE_TO_PR.md)** step by step and read **[CONTRIBUTING.md](CONTRIBUTING.md)**.

## Non-Negotiable Rules

1. **Target `develop`, never `master`.** Branch from `origin/develop` (`fix/<scope>-<slug>`, `feat/<scope>-<slug>`, `chore/<scope>-<slug>`).
2. **Strict objective & shortest possible PR.** Solve **only** the stated issue with the smallest possible diff and fewest files touched. Every modified line must trace directly to the issue's root cause — no opportunistic refactors, no renaming untouched code, no formatting untouched files, no unrelated dependency/CI/doc edits. If a fix requires >5 files or >~300 non-test lines, stop and ask the human whether to split it.
3. **Check for duplicate PRs first.** Run `gh pr list --state open --search "<issue>"` before writing code.
4. **Test the compiled binary BEFORE and AFTER.**
   - Build with `cargo build --bin rtk` (and `cargo build --manifest-path proxy/Cargo.toml` if touching `proxy/`).
   - Invoke **`./target/debug/rtk`** explicitly — never rely on an ambient `rtk` binary in `$PATH`.
   - Include the exact command, **Before (`develop`)** output, **After (PR)** output, and exit codes in the PR description.
5. **Live host/tool verification (or Draft).**
   - Changes to hooks/agent integrations (`claude`, `cursor`, `codex`, `opencode`, `gemini`, `copilot`, etc.) or CLI filters must be tested against the real target tool/agent.
   - If the target tool/agent is unavailable locally, open the PR as **`--draft`** and state `Not tested live on <tool>` explicitly. Never fabricate test output.
6. **TDD & real fixtures.** Write a failing regression test first (RED → GREEN). Prefer real captured CLI output over synthetic LLM-invented strings. Keep tests machine-independent (`test_isolation` / `common::rtk_command()`).
7. **Pre-commit quality gate (after the last edit):**
   ```bash
   cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test --all
   ```
   If `proxy/` was modified (separate Cargo workspace), run `fmt`, `clippy --all-targets -- -D warnings`, and `test` with `--manifest-path proxy/Cargo.toml` as well.
   If a TOML filter was modified, also run `./target/debug/rtk verify --filter <name>`.
8. **Security & RTK invariants:**
   - **Hooks/permissions**: never upgrade `Default`/`Ask` to `Allow`; keep `Deny` and fail-closed config loading; shell hooks must pass `--` before `"$CMD"` and scrub `RTK_REWRITE_HOST` before emitting `allow`.
   - **Network**: no silent/opt-out outbound calls without maintainer approval; enforce `.https_only(true)` and checksum/signature verification on downloads; no credential-forwarding 3xx redirects in `proxy/`.
   - **Runtime**: no `.unwrap()` in production code, `anyhow::Result` with `.context(...)`, `LazyLock` for regexes, no async runtime in the CLI (`<10ms` startup), preserve child exit codes, use `guard::never_worse` / `runner::emit_guarded`.
9. **Diff hygiene & concise human-reviewed communication.** Keep diffs minimal and PR descriptions short (1–3 factual bullets + real Before/After binary output — no verbose AI boilerplate). Never commit stray files (`*.patch`, logs, scratch artifacts) or edit `CHANGELOG.md` manually.
10. **Human review & CLA reminder.** Never submit an unattended autonomous PR or post unreviewed AI replies on review threads. Every contributor must sign the **CLA** via the CLA Assistant comment on their first PR (`license/cla` must be `SUCCESS` before merge). **Agents must never attempt to sign a CLA** — always remind the human contributor to sign it after opening the PR.

## Autonomy Boundaries

- **Run autonomously:** reading code, writing/running targeted tests, `cargo build --bin rtk`, testing `./target/debug/rtk` in an isolated temp dir, `cargo fmt --check`, `cargo clippy`.
- **Ask the human first:** adding/bumping crates in `Cargo.toml`, editing `.github/workflows/`, changing hook permission defaults, adding any outbound network call, exceeding ~5 files or ~300 non-test lines, pushing branches, or opening/commenting on PRs.
