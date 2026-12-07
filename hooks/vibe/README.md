# Mistral Vibe Hooks

> Part of [`hooks/`](../README.md)

## Specifics

- Uses the `rtk hook vibe` Rust binary (not a shell script) -- no `jq` dependency
- `pre_tool` hook declared in `~/.vibe/hooks.toml` (user-scoped) with `match = "bash"` and `strict = false`
- Reads Vibe's stdin JSON payload (`tool_name`, `tool_input.command`, `hook_event_name`, `session_id`)
- Returns `hook_specific_output.tool_input.command` for transparent rewrite plus a `system_message` for UI visibility
- Non-bash tool / empty command / malformed JSON / RTK-unknown command → passthrough (exit 0, empty stdout)
- RTK permission deny → `{"decision":"deny","reason":"..."}`
- New-release notice: a second entry, `rtk-update` (`type = "session_start"`, `command = "rtk hook notice --vibe"`), shows a pending release once as its own line at session start (`✓ [rtk-update] v… is out`). Its `system_message` never reaches the model, and it prints nothing when there is no release to announce. Without that entry (an install from an older rtk), the `pre_tool` answer carries the notice instead, folded under the tool row; re-running `rtk init -g --agent vibe` adds it
- Alongside the hook, a system prompt at `~/.vibe/prompts/rtk.md` is installed as a belt-and-suspenders fallback (skip with `--hook-only`); its content follows `awareness.level` in config.toml (`../rtk-awareness*.md`)
- Installed globally via `rtk init -g --agent vibe`; there is no project-scoped variant

## Notes

- The hook is a subcommand of the RTK binary (`rtk hook vibe`); no separate script or plugin file is installed
- Vibe hook contract reference: https://docs.mistral.ai/vibe/code/cli/hooks
