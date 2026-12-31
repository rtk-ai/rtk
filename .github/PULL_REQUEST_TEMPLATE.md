## Summary
<!-- What does this PR do? Keep it short (1-3 bullet points). -->

-

<!-- Link the issue: "Fixes #123" if fully resolved, "Refs #123" if partial. -->
Fixes #

## Compiled binary verification (mandatory)
<!-- Build with `cargo build --bin rtk` and run `./target/debug/rtk` (NOT an older `rtk` in `$PATH`).
     Paste the exact command and real before/after outputs observed after your last commit. -->

Command:
```sh
./target/debug/rtk ...
```

Before (`develop`):
```text

```

After (this PR):
```text

```

## Test plan
<!-- Check only what you actually ran after your final commit. -->

- [ ] Checked for duplicate open PRs on this issue
- [ ] Diff is minimal and strictly scoped to the issue (no unrelated refactors or stray files)
- [ ] `cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test --all` (plus `proxy/` checks if `proxy/` was modified)
- [ ] Compiled binary (`./target/debug/rtk` or `./target/release/rtk`) verified before and after above
- [ ] Tested live against the target tool / host agent (`<tool & version>`) — *or PR opened as **Draft** with untested areas noted below*
- [ ] CLA signed via the CLA Assistant comment (required before merge — a human must sign)

<!-- Transparency: AI-assisted PRs are welcome when reviewed and tested by the author. -->
AI-assisted: no / yes (if yes, confirm you reviewed the full diff and ran the compiled binary above)

> **Important:** All PRs must target the `develop` branch (not `master`).
<!-- Relative links here resolve against the PR URL, not the repo tree: ../blob/develop/X
     is what reaches github.com/<owner>/<repo>/blob/develop/X. ../X gives a 404. -->
> See [CONTRIBUTING.md](../blob/develop/CONTRIBUTING.md) and the [Issue-to-PR Playbook](../blob/develop/docs/contributing/ISSUE_TO_PR.md) for details.
