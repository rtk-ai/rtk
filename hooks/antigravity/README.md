# Google Antigravity Hooks

> Part of [`hooks/`](../README.md)

## Specifics

- Native programmatic `PreToolUse` lifecycle hook (`rtk hook antigravity`) providing transparent command rewriting via `overwrite.CommandLine`
- Supported across all Antigravity surfaces: Antigravity CLI (`agy`), Antigravity IDE, and Antigravity 2.0
- New-release notice: a second named hook, `rtk-update`, runs `rtk hook notice --antigravity` on `SessionStart`. A pending release comes back as an `errorMessage` step, which Antigravity shows once as `⚠ [rtk] v… is out` and never sends to the model (verified on agy 1.5.25). The PreToolUse `reason` has no such channel: agy neither shows nor sends it. With nothing to announce the hook prints nothing. Under `agy -p` there is no UI, so the notice goes unseen there (the run still exits 0)
- Installs the awareness file selected by `awareness.level` as `rules/AGENTS.md` inside the plugin (plain markdown, applied whenever the plugin is active)
- Uses Antigravity's modular Plugin architecture:
  - Local workspace: `.agents/plugins/rtk/`
  - Global scope: `~/.gemini/config/plugins/rtk/`
- Full lifecycle support:
  - Setup: `rtk init --agent antigravity` (or `rtk init -g --agent antigravity`)
  - Preview: `rtk init --agent antigravity --dry-run`
  - Uninstallation: `rtk init --agent antigravity --uninstall` (or `rtk init -g --agent antigravity --uninstall`)

## Permission Evaluation Note

Antigravity evaluates its tool permissions *after* lifecycle hooks rewrite commands. If you maintain strict command allowlists, ensure permitted commands account for `rtk` (e.g. `command(rtk git status)` or `command(rtk *)`).
