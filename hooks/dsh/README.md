# RTK for DeepSeek Harness (DSH)

> Part of [`hooks/`](../README.md)

## Specifics

- Prompt-level guidance only (no programmatic hook) -- DSH's `tools/pre-execute` event (`@deepseek-ai/dsh-tools`) is allow/deny-only by design and cannot rewrite `exec.arguments`, so there is no `PreToolUse`-style hook here the way there is for Claude Code, Codex, or Cursor
- Installs `../rtk-awareness-full.md` (shared, agent-neutral): the instruction to prefix every shell command with `rtk`, plus meta commands. No hook, so the `full` level is always used regardless of `awareness.level`
- Installed to `AGENTS.md`, which DSH reads from the project root (project-local `rtk init --agent dsh`) and from `$DSH_HOME` (default `~/.dsh`, override with `$DSH_HOME`) for a global install (`rtk init -g --agent dsh`)
- `rtk init -g --agent dsh --uninstall` removes the block from `$DSH_HOME/AGENTS.md`; the project-local form removes it from `./AGENTS.md`

## Known limitation

Since there is no command-rewrite hook, DSH itself cannot be made to run `rtk <cmd>` instead of `<cmd>` — the agent has to be told to do it, and may not always comply. A real rewrite seam does exist (DSH's `ctx.shell.execute`, a cordis service every bash/pwsh tool call resolves through), and is tracked as a follow-up in [rtk-ai/rtk#5343](https://github.com/rtk-ai/rtk/issues/5343), separate from this instructions-only support.
