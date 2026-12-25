---
title: Configuration
description: Customize RTK behavior via config.toml, environment variables, and per-project filters
sidebar:
  order: 4
---

# Configuration

## Config file location

| Platform | Path |
|----------|------|
| Linux | `~/.config/rtk/config.toml` |
| macOS | `~/Library/Application Support/rtk/config.toml` |

```bash
rtk config            # show current configuration
rtk config --create   # create config file with defaults
```

## Full config structure

```toml
[tracking]
enabled = true              # enable/disable token tracking
history_days = 90           # retention in days (auto-cleanup)
database_path = "/custom/path/history.db"   # optional override

[display]
colors = true               # colored output
emoji = true                # use emojis in output
max_width = 120             # maximum output width
pro_hint = true             # rtk gain mentions RTK Pro once a day after your first week (terminal only)

[filters]
# These apply to file-reading commands (ls, find, grep, cat/rtk read).
# Paths matching these patterns are excluded from output, keeping noise low.
ignore_dirs = [".git", "node_modules", "target", "__pycache__", ".venv", "vendor"]
ignore_files = ["*.lock", "*.min.js", "*.min.css"]

[retriever]
mode = "sqlite"             # sqlite (default) | tee (legacy files) | disabled
max_entry_bytes = 10485760  # sqlite: 10 MiB per entry
max_entries = 200           # sqlite: FIFO cap (0 = no cap)
retention_days = 30         # sqlite: age eviction (0 = off)
compression = true          # sqlite: gzip blobs (lossless)
# database_path = "/custom/recall.db"
tee_max_files = 20          # tee mode: rotation
tee_max_file_size = 1048576 # tee mode: per-file cap
tee_on_success = false      # tee mode: legacy `mode = "always"`, archive successful runs too
# tee_directory = "/custom/tee/dir"

[telemetry]
enabled = false             # opt-in anonymous daily ping (off by default) — see Telemetry & Privacy

[updates]
check = true                # daily check for a newer release, shown to you, never to the model
install = false             # also install it (opt-in) — see Updating rtk

[hooks]
exclude_commands = []       # commands to never auto-rewrite
suppress_hook_warning = false # suppress the missing-hook warning only
wrap_fish_scripts = false   # opt in to handing a fish script back as `rtk run --shell fish -c '…'`

[awareness]
level = "default"           # "default", "high", "full" — see Awareness level
```

For full details on what is collected, opt-out options, and GDPR rights, see [Telemetry & Privacy](../resources/telemetry.md).

## Awareness level

`rtk init` writes a short instructions file for your agent (`~/.claude/RTK.md`, `~/.gemini/GEMINI.md`, …).
`awareness.level` sets how much it says about RTK. Output is condensed the same way at every level.

| Level | The agent is told | Pick it when |
|-------|-------------------|--------------|
| `default` | How to read condensed output. Nothing about RTK. | Hook-based agent, RTK stays invisible. |
| `high` | `default` + what RTK is and `rtk gain`, `rtk bypass`, `RTK_DISABLED=1`, `rtk discover`. | You want to ask the agent about savings or to bypass RTK. |
| `full` | `high` + "prefix external programs with `rtk`"; leave shell builtins and keywords unprefixed. | Agent without a hook, or you want the agent to drive RTK itself. |

```toml
[awareness]
level = "high"
```

Re-run `rtk init -g` (or your agent's init command) to rewrite the file.

Agents without a hook (Codex CLI, Cline, Windsurf, Kilo Code, Kimi) always get `full`,
since the agent must type `rtk` itself. `rtk init` prints a note when it does this.

## Environment variables

| Variable | Description |
|----------|-------------|
| `RTK_DISABLED=1` | Disable RTK for a single command (`RTK_DISABLED=1 git status`) |
| `RTK_RECALL=0` | Disable the recall store for a single command |
| `RTK_RECALL_DB` | Override the recall database path |
| `RTK_TEE=0` | Legacy alias of `RTK_RECALL=0` (still honored) |
| `RTK_TEE_DIR` | Override the tee directory (tee mode) |
| `RTK_INIT_PROJECTS` | Override the file where `rtk init` lists the projects it set up, which `rtk init -g --uninstall` cleans |
| `RTK_TELEMETRY_DISABLED=1` | Disable telemetry |
| `RTK_NO_UPDATE_CHECK=1` | Disable the new-release check and notice (also off when `CI` is set) |
| `RTK_HOOK_AUDIT=1` | Enable hook audit logging |
| `RTK_SUPPRESS_HOOK_WARNING=1` | Suppress the missing-hook warning only (not the outdated-hook upgrade prompt); `true`, `yes`, `on` also accepted |
| `RTK_SUPPRESS_HOOK_WARNING=0` | Force the missing-hook warning back on, overriding `hooks.suppress_hook_warning`; `false`, `no`, `off` also accepted |
| `SKIP_ENV_VALIDATION=1` | Skip env validation (useful with Next.js) |

## Recall system

When a command fails — or a filter trims a long list — RTK persists the full output to an embedded database and prints a recall hint:

```
FAILED: 2/15 tests
[full output: rtk recall 36365b69eda6c4f1]
```

Your AI assistant runs `rtk recall <hash>` exactly as printed in the hint — that is the whole agent interface. For humans inspecting the store: `rtk recall <hash> --full | --from N | --lines N | --grep PAT` and `rtk recall --list`. Storage is byte-faithful (`BLOB` + lossless gzip); the stored input is the captured command text, as with the previous tee files.

### Choosing the recovery mode

The simplest way is the CLI — no file editing needed:

```bash
rtk config recall           # show the active mode and its source
rtk config recall sqlite    # hash-addressed sqlite store (default)
rtk config recall tee       # legacy .log files in ~/.local/share/rtk/tee/
rtk config recall disabled  # no recovery storage
```

Setting a mode rewrites only the relevant keys in `config.toml` (comments and other sections are preserved), and migrates a legacy `[tee]` section — its `max_files`/`max_file_size`/`directory` values are carried over. The equivalent config field, if you prefer editing the file directly, is `[retriever] mode = "sqlite" | "tee" | "disabled"` (see the full structure above).

To see how often your assistant actually goes back for elided output — and which filter caps deserve tuning — see [`rtk gain --recalls`](../analytics/gain.md#recall-efficiency).

| Setting | Default | Description |
|---------|---------|-------------|
| `retriever.mode` | `"sqlite"` | `sqlite` (default), `tee` (legacy files), `disabled` |
| `retriever.max_entry_bytes` | `10485760` | Per-entry storage cap (10 MiB) |
| `retriever.max_entries` | `200` | FIFO cap on retained entries (0 = no cap) |
| `retriever.retention_days` | `30` | Age eviction in days (0 = off) |
| `retriever.compression` | `true` | gzip stored blobs (lossless) |
| `retriever.tee_max_files` | `20` | tee mode: how many files are kept before rotation |
| `retriever.tee_max_file_size` | `1048576` | tee mode: per-file cap (1 MiB) |
| `retriever.tee_on_success` | `false` | tee mode: also archive successful runs — the legacy `[tee] mode = "always"` |
| Max file size | 1 MB | Truncated above this |

## Excluding commands from auto-rewrite

Prevent specific commands from being rewritten by the hook:

```toml
[hooks]
exclude_commands = ["git rebase", "git cherry-pick", "docker exec"]
```

Patterns match against the full command after stripping env prefixes (`VAR=val`), so `"psql"` excludes both `psql -h localhost` and `PGPASSWORD=x psql -h localhost`.

Subcommand patterns work too: `"git push"` excludes `git push origin main` but not `git status`.

An entry names a tool RTK has a filter for, and covers the wrapper, interpreter and path spellings
of it. Before matching, RTK peels those off the command and matches what is left, so
`"playwright"` excludes `playwright test`, `npx playwright test` and `pnpm exec playwright test`
alike; `"pytest"` also covers `python3 -m pytest tests/`, and `"phpunit"` covers
`vendor/bin/phpunit` and `php vendor/bin/phpunit`.

Two spellings are not peeled, and still rewrite despite a matching entry:

| Entry | Command | Why |
|---|---|---|
| `"gradlew"`, `"mvn"` | `gradlew.bat build`, `mvnw.cmd test` | Path stripping splits on `/`, so a `.bat`/`.cmd` spelling never reduces to the tool name. `./gradlew` and `gradlew` are both excluded. |
| `"golangci-lint"` | `golangci run ./...` | `golangci run` is one of the rule's own aliases and is kept whole, so it does not match the `golangci-lint` entry. Exclude `"golangci"` as well to cover it. |

A tool RTK has no filter of its own for is matched as typed, because RTK only sees the wrapper:
with `["my-tool"]`, `npx my-tool` still rewrites to `rtk npx my-tool`. Exclude `"npx"` to stop
that.

The arguments are kept when peeling, so an anchored pattern still narrows the way you wrote it:
`"^ls$"` excludes a bare `ls` without swallowing `ls -la`. Matching stays exact — `"go"` never
excludes `golangci-lint`, subcommand patterns stay literal (`"git push"` does not widen to all of
`git`), and an entry never leaks to a different tool that happens to share an RTK filter: `"read"`
does not exclude `cat`, and `"eslint"` does not exclude `biome`.

Patterns starting with `^` are treated as regex:

```toml
[hooks]
exclude_commands = ["^curl", "^wget", "git rebase"]
```

Invalid regex patterns fall back to prefix matching.

Or for a single invocation:

```bash
RTK_DISABLED=1 git rebase main
```

## Telemetry

Telemetry is **off by default** and only runs after you opt in — `rtk init` asks, or run `rtk telemetry enable`. Once enabled, RTK sends at most one anonymous ping per day. No personal data, no file paths, no command content.

Data sent: device hash, version, OS, architecture, command count/24h, top commands, savings %.

To opt out again:

```bash
rtk telemetry disable              # withdraw consent
export RTK_TELEMETRY_DISABLED=1    # block telemetry regardless of config
```

## New-release notice

Once a day at most, a command that finishes starts `rtk update-check` in the background: a detached process that asks GitHub which release is the latest (it reads the redirect of `github.com/rtk-ai/rtk/releases/latest`, and sends nothing but a `User-Agent`). No command waits on it.

When a newer release is out, rtk tells you, never your agent's model:

- in a terminal, after `rtk --version` and `rtk gain`, on stderr, only when stderr is a terminal;
- in your agent's UI, once per release, through a channel the agent shows you and does not send to the model: Claude Code, Codex, Copilot CLI, Factory Droid and Gemini CLI on the command hook, OpenCode 2.x as a toast, Mistral Vibe and Antigravity when a session starts. Agents without such a channel (Cursor, Trae, VS Code Copilot Chat, rules-file integrations) get no notice.

The notice names the upgrade command for the way rtk was installed (Homebrew, winget, cargo, `rtk update` for a binary from the install script) when its path tells, and the releases page otherwise. Turn it off with `[updates] check = false` or `RTK_NO_UPDATE_CHECK=1`.

## Updating rtk

`rtk update` installs the latest release over the rtk that runs it; `rtk update --check` only says whether one is out. The install:

1. reads the release's `checksums.txt` and downloads the archive for your platform and edition;
2. compares the archive's SHA-256 with the one listed;
3. writes the new binary next to the installed one and runs it once (`--version`): it must start on your machine and report the release;
4. renames it over the installed one, which is kept until that worked and put back if it did not.

The checksum comes from the same release as the archive, as it does for `install.sh`: it catches a damaged download, not a compromised release.

`rtk update` replaces only a binary nothing else owns, such as one from the install script. For an rtk from Homebrew, winget, cargo or a system package (`/usr/bin`), it names the command to use instead and exits 1. It does not replace the binary on Windows.

### Automatic install

Off by default. With

```toml
[updates]
install = true
```

the daily background check installs a newer release when it finds one, through the same four steps, and prints nothing. The next command is the new rtk, and you are told once, in the terminal or your agent's UI, that rtk updated itself. Where `rtk update` would not replace the binary, nothing is installed and you keep getting the notice. A release whose install failed is not tried again by itself: you get the usual notice, and `rtk update --check` shows why.

`[updates] check = false`, `RTK_NO_UPDATE_CHECK=1` and `CI` turn the automatic install off along with the check. `rtk update` still works: you asked for it.

## Custom filters

Add your own filters (or override built-ins) in either location:

- **Project-local** — `.rtk/filters.toml` in your project root (committed with the repo)
- **User-global** — `~/.config/rtk/filters.toml` (applies to every project)

See [`src/filters/README.md`](https://github.com/rtk-ai/rtk/blob/master/src/filters/README.md) for the full TOML DSL reference.

### Trusting custom filters

Because a filter can rewrite what your AI assistant sees, custom filter files are **not applied until you trust them**. An untrusted (or edited) filter file is skipped silently on the command path. You review and manage trust with explicit commands:

```bash
rtk trust      # shows each filter and asks to confirm (--yes to skip the prompt)
rtk untrust    # revokes trust
```

`rtk init` also detects existing filters and lets you enable them — interactively, or non-interactively with `--trust-filters` / `--no-trust-filters`. Trust is tied to the file's contents (SHA-256), so editing a trusted file requires re-running `rtk trust`.

> **Upgrading:** earlier versions applied `~/.config/rtk/filters.toml` without trust. After upgrading, the user-global file is gated like project filters — if you already relied on a global filter, run `rtk trust` once to re-enable it.
