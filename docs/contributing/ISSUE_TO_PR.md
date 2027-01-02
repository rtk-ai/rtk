# Issue-to-PR Playbook (Humans & Coding Agents)

End-to-end checklist for turning a GitHub issue into a clean, merge-ready Pull Request on `rtk`.
Contributors can hand this file directly to any coding agent (Claude Code, Codex, Cursor, OpenCode, Gemini CLI, Copilot, Windsurf, Amp, Antigravity):

> *"Follow `docs/contributing/ISSUE_TO_PR.md` to fix issue #1234."*

Every gate below is **mandatory**. Stop and report to the human contributor if any gate cannot be satisfied.

---

## Gate 1 — Issue, Scope & Duplicate Check (Before Writing Code)

1. Read the full issue and **all comments**:
   ```bash
   gh issue view <ISSUE_NUMBER> --comments
   ```
2. **Check for existing open PRs** on the same issue to avoid duplicate PRs:
   ```bash
   gh pr list --state open --search "<ISSUE_NUMBER>"
   ```
   If an open PR already addresses the issue, **stop** — review, test, or improve that PR instead of opening a competing one.
3. Verify the change is **in scope** per [CONTRIBUTING.md](../../CONTRIBUTING.md#what-belongs-in-rtk) (do not implement features that conflict with RTK Pro such as secret redaction or blocking dangerous commands).
4. Create a clean branch from the latest `origin/develop` (never `master`):
   ```bash
   git fetch origin develop
   git checkout -b fix/<scope>-<short-slug> origin/develop
   ```

---

## Gate 2 — Reproduce BEFORE on the Compiled Binary (`develop`)

Unit tests alone are not enough. Confirm the bug exists on the freshly built binary before changing anything:

1. Build `rtk` (and `proxy/` if the issue touches `proxy/`):
   ```bash
   cargo build --bin rtk
   # If proxy/ is involved:
   # cargo build --manifest-path proxy/Cargo.toml
   ```
2. Run the **compiled binary explicitly** (`./target/debug/rtk` — **never** an ambient `rtk` from `$PATH`) with an isolated `HOME` / temp directory so local user configs do not skew results:
   ```bash
   TMP_HOME=$(mktemp -d)
   HOME="$TMP_HOME" ./target/debug/rtk <exact-repro-command>
   echo "exit=$?"
   ```
3. Save the exact command, stdout/stderr, and exit code as your **Before (`develop`)** baseline.
4. If the issue does **not** reproduce on current `origin/develop`, stop and check whether it was already fixed.

---

## Gate 3 — Minimal TDD Fix (Red → Green → Refactor)

1. Write a focused regression test in the affected module (`#[cfg(test)] mod tests`) or `tests/`.
   - For CLI output filters, prefer **real captured command output** over LLM-invented synthetic strings whenever formatting matters.
   - Follow machine-independence rules: use `test_isolation` / `common::rtk_command()`, never mutate the ambient repo, never assert on localized third-party error messages.
2. **Verify RED**: run the new test before editing production code and confirm it fails for the right reason.
3. Implement the **smallest, shortest possible fix** that strictly solves the issue's root cause:
   - **Strict objective**: every changed line must be necessary to resolve the issue — nothing else.
   - **Keep PRs short**: touch the fewest files and lines possible. Do **not** refactor adjacent code, rename untouched symbols, clean up surrounding style, or bump unrelated dependencies. If a fix requires >5 files or >~300 non-test lines, stop and ask the human whether to split it into smaller PRs.
   - Reuse existing helpers (`core::toml_filter`, `core::runner::emit_guarded`, `discover::registry`, etc.).
4. **Verify GREEN**: confirm the new test and related suite pass.

---

## Gate 4 — Verify AFTER on the Compiled Binary + Live Tool / Agent

1. Rebuild the binary after your final edit:
   ```bash
   cargo build --bin rtk
   ```
2. Run the **exact same command** from Gate 2 against `./target/debug/rtk` and record the **After (this PR)** output and exit code. Confirm the issue is genuinely fixed and check at least one non-regression case.
3. **TOML filters**: run the built-in verifier on the freshly compiled binary:
   ```bash
   HOME="$TMP_HOME" ./target/debug/rtk verify --filter <filter-name>
   HOME="$TMP_HOME" ./target/debug/rtk verify --require-all
   ```
4. **Hooks, agent integrations, and CLI filters — live test rule**:
   - Test against the **real target CLI or host agent** (`claude`, `cursor-agent`, `codex`, `opencode`, `npm`, `git`, `docker`, etc.) whenever possible and note the exact version tested.
   - If the target host/tool is not installed in your environment, **do not guess or claim it works** — open the PR as a **`Draft`** (`gh pr create --draft`) and explicitly write `Not tested live on <tool/agent>`.

---

## Gate 5 — Security & RTK Invariants Self-Review

Check every item that applies to your diff:

- **Hooks & permissions (`src/hooks/`, `hooks/`, `openclaw/`, `opencode/`, `pi/`, `hermes/`)**:
  - Never upgrade `Default` or `Ask` verdicts to `Allow`.
  - Preserve `Deny` rules and **fail-closed** behavior when config files are unreadable or malformed.
  - In shell hooks delegating to `rtk rewrite`, pass `--` before `"$CMD"` and scrub `RTK_REWRITE_HOST` (`env -u RTK_REWRITE_HOST`) whenever exit 0 emits an allow.
- **Network & downloads**:
  - Do not introduce silent or opt-out outbound network calls without prior maintainer agreement.
  - Any HTTP download must enforce `.https_only(true)` and verify integrity (SHA-256 / cryptographic signature).
  - In `proxy/`, never follow 3xx redirects with credentials or loosen `Host`/`Origin`/loopback boundaries.
- **Core RTK guarantees**:
  - Preserve child process exit codes.
  - Wrap filtered output with `guard::never_worse` / `runner::emit_guarded` so RTK never emits more bytes than raw output.
  - Filters must achieve ≥20% bash output byte reduction without stripping explicitly requested flags/details.
  - Production Rust code: `anyhow::Result` with `.context(...)`, no `.unwrap()`, `LazyLock` for regexes, no async runtime in the CLI (`<10ms` startup budget).

---

## Gate 6 — Mandatory Quality Checks & Diff Hygiene

Run all checks **after your last edit**:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all
```

If you touched `proxy/`, also run:

```bash
cargo fmt --manifest-path proxy/Cargo.toml --all -- --check
cargo clippy --manifest-path proxy/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path proxy/Cargo.toml
```

Then inspect your diff for cleanliness:

```bash
git status
git diff --stat origin/develop...HEAD
```

- Remove any stray or agent-generated files (`*.patch`, temp logs, debug scripts).
- If a JS/TS plugin ships compiled files (e.g. `dist/`), ensure they are freshly rebuilt from source and in sync.
- Never edit `CHANGELOG.md` manually (managed by `release-please`).

---

## Gate 7 — Open the PR & Sign the CLA

1. Use a Conventional Commit title (`fix(scope): ...`, `feat(scope): ...`, `perf(scope): ...`, `docs(scope): ...`) and target **`develop`**.
2. Fill out [`.github/PULL_REQUEST_TEMPLATE.md`](../../.github/PULL_REQUEST_TEMPLATE.md) concisely (human-reviewed, **no verbose AI wall-of-text summaries**):
   - Keep the summary to 1–3 factual bullets directly tied to the issue.
   - Link the issue (`Fixes #<N>` if fully resolved, `Refs #<N>` if partial).
   - Paste the **exact command** and **Before / After** output from `./target/debug/rtk` (never fabricate or extrapolate output).
   - State honestly whether the PR is AI-assisted and call out anything that could not be tested live.
   - **Stop for human review before opening the PR** — fully autonomous, unreviewed PR submissions and AI-generated review replies are not accepted.
3. **CLA — mandatory before merge**:
   - After opening the PR, check for the **CLA Assistant** comment (`license/cla` status check).
   - **PRs with `license/cla` pending cannot be merged.**
   - **If you are an AI agent**: you cannot legally sign a CLA. Explicitly remind the human contributor to click the CLA Assistant link and verify that `license/cla` turns `SUCCESS`.

---

## Common Failure Modes to Avoid

- Running `rtk ...` instead of `./target/debug/rtk ...` and accidentally testing an older installed binary.
- Opening a duplicate PR without checking `gh pr list --state open --search "<ISSUE_NUMBER>"`.
- Submitting a hook/agent PR that was only unit-tested against mocked JSON without marking it `Draft`.
- Checking boxes in the PR template for commands that were not actually run after the last commit.
- Leaving `license/cla` unsigned after opening the PR.
- Bundling unrelated refactors, formatting changes, or stray agent files into a bugfix PR.
