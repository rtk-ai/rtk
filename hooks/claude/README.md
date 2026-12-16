# Claude Code Hooks

> Part of [`hooks/`](../README.md)

## Specifics

- `rtk-rewrite.sh` is the legacy shell hook, kept for reference and for the version check in `hook_check.rs`. Since v0.37.2 `rtk init -g` registers the native `rtk hook claude` command in `settings.json` instead, and deletes this script (with its `.rtk-hook.sha256`) when an older install left it
- Shell-based `PreToolUse` hook -- requires `jq` for JSON parsing
- Returns `updatedInput` JSON for transparent command rewrite (agent doesn't know RTK is involved)
- Exits silently (exit 0) on any failure: jq missing, rtk missing, rtk too old (< 0.25.0), no match
- Version guard checks `rtk --version` against minimum 0.25.0
- `../rtk-awareness.md` (or `-high` / `-full`, per `awareness.level` in config.toml) is the instructions file `rtk init -g` writes to `~/.claude/RTK.md` and references from `~/.claude/CLAUDE.md` as `@RTK.md`; a project-only `rtk init` puts it in `./CLAUDE.md` as a block

## Bash sandbox

Claude Code's Bash sandbox cannot write RTK's data folder by default. Filtered
commands still run, but nothing is recorded for `rtk gain`, and output RTK cuts
cannot be stored for `rtk recall`; RTK then prints
`[rtk] recall store unavailable (...)` once per command instead of a recall hint.

To opt in, add the data folder to the sandbox's write list in
`~/.claude/settings.json` (macOS path shown; on Linux `~/.local/share/rtk`):

```json
"sandbox": { "filesystem": { "allowWrite": ["~/Library/Application Support/rtk"] } }
```

`RTK_DB_PATH` and `RTK_RECALL_DB` move the history and recall databases; if you
set them, allow their folders instead.
