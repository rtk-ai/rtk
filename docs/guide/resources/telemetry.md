---
title: Telemetry & Privacy
description: What RTK collects, how to opt out, and your GDPR rights
sidebar:
  order: 4
---

# Telemetry & Privacy

Telemetry is **off by default**. RTK sends nothing until you give explicit consent, either at the `rtk init` question or with `rtk telemetry enable`. Once enabled, RTK sends anonymous, aggregate usage metrics at most once per day.

## Data Collector

**Entity**: `RTK AI Labs`
**Contact**: contact@rtk-ai.app

## How it works

1. **Once per day** (23-hour interval), RTK sends a single HTTPS POST to the telemetry endpoint
2. The ping runs in a **background thread** and never blocks the CLI (2-second timeout)
3. A marker file prevents duplicate pings within the interval
4. If the server is unreachable, the ping is silently dropped — no retries, no queue

## What is collected

Example values below are illustrative.

### Identity (anonymous)

| Field | Example | Description |
|-------|---------|-------------|
| `device_hash` | `a3f8c9...` (64 hex chars) | SHA-256 of a per-device random salt stored locally (`~/.local/share/rtk/.device_salt`). Not reversible. No hostname or username included. |

### Environment

| Field | Example | Description |
|-------|---------|-------------|
| `version` | `1.0.0` | RTK version |
| `os` | `macos` | Operating system |
| `arch` | `aarch64` | CPU architecture |
| `install_method` | `homebrew` | How RTK was installed (homebrew/cargo/script/nix/other) |

### Usage volume

| Field | Example | Description |
|-------|---------|-------------|
| `commands_24h` | `100` | Commands run in the last 24 hours |
| `commands_total` | `10000` | Commands run since install |
| `top_commands` | `["git", "cargo", "other"]` | Most used tools (names only, max 5). See [Tool names](#tool-names) |
| `tokens_saved_24h` | `100000` | Estimated tokens saved in the last 24 hours |
| `tokens_saved_total` | `10000000` | Estimated tokens saved since install |
| `savings_pct` | `70.0` | Overall bash output reduction |

### Filter quality

| Field | Example | Description |
|-------|---------|-------------|
| `passthrough_top` | `["make:10", "other:5"]` | Top 5 programs with 0% bash output reduction, with their call counts. See [Tool names](#tool-names) |
| `parse_failures_24h` | `0` | How often, in the last 24 hours, a command sent through RTK was not one its own command parser accepts (a tool without a built-in filter, or a flag it does not know) and went through the fallback instead: a TOML filter when one matches, the unfiltered command otherwise |
| `parse_failures_30d` | `{"total":3,"recovered":3,"top":["pnpm:3"]}` | The same over 30 days: how often it happened (`total`), how often the fallback could start the command (`recovered`), and for which tools (max 5). See [Tool names](#tool-names) |
| `low_savings_commands` | `["rtk <cmd>:25%"]` | Commands with a weighted bash output reduction below 30% (net-negative ones included). The rate is `SUM(saved)/SUM(input)` over every call of the command, the same figure as the `rtk gain` By Command table. Exact 0% is reported in `passthrough_top` instead. A command whose tool is not a public name is left out |
| `avg_savings_per_command` | `70.0` | Unweighted average of per-command reduction rates across distinct command names; commands that never had any input are skipped |
| `recall_mode` | `sqlite` | Which recovery mode is active (`sqlite`/`tee`/`disabled`) |
| `recall_stats` | `[{"filter":"grep","mode":"sqlite","elisions":100,"recalls":5}]` | Per filter: how often output was shortened and how often the hidden part was read back. Counters only. See [Tool names](#tool-names) |

### Tool names

Every name RTK sends comes from a fixed list of public tools and subcommands built into the binary (`git`, `cargo`, `terraform`, `status`, `build`, ...). A program that is not on the list, such as one of your own scripts, an internal CLI or a git alias, is never sent by name: it is counted as `other`, or left out.

The same rule covers every other name in the payload: compression methods, pipelines, providers and model families are sent only when they match a name built into RTK.

`command_stats_30d`, `parse_failures_30d`, `hook_decisions_30d`, `hook_defers_30d`, `hook_unrewritten_top`, `engine_30d` and `proxy_30d` are sent as `null`, not as zero, when RTK has nothing to read them from or could not read it that day.

### Ecosystem distribution

| Field | Example | Description |
|-------|---------|-------------|
| `ecosystem_mix` | `{"git": 50, "cargo": 20, "js": 10}` | Share of commands per tool category, in percent |

### Activity

| Field | Example | Description |
|-------|---------|-------------|
| `first_seen_days` | `30` | Installation age in days |
| `active_days_30d` | `20` | Days with at least 1 command in the last 30 days |

### Economics

| Field | Example | Description |
|-------|---------|-------------|
| `tokens_saved_30d` | `1000000` | Estimated tokens saved in the last 30 days |
| `estimated_savings_usd_30d` | — | A USD value derived from the estimated tokens saved and a fixed per-token rate. It is not a measured cost and does not reflect any provider's pricing |

### Integration

| Field | Example | Description |
|-------|---------|-------------|
| `hook_type` | `claude` | Which AI agent has RTK installed, as a hook, a plugin or an instructions file (claude/gemini/codex/cursor/vibe/opencode/antigravity/droid/trae/hermes/pi/copilot/omp/windsurf/cline/kilocode/kimi/none, or `unknown` when no home directory is found). One value: the first agent found |
| `custom_toml_filters` | `1` | Number of custom filter files in use (`.rtk/filters.toml` and your global `filters.toml`), 0 to 2 |

### Configuration

| Field | Example | Description |
|-------|---------|-------------|
| `has_config_toml` | `true` | Whether a `config.toml` exists |
| `exclude_commands_count` | `2` | Number of entries in `hooks.exclude_commands` |
| `projects_count` | `5` | Number of distinct project paths |

### Feature usage

| Field | Example | Description |
|-------|---------|-------------|
| `meta_usage` | `{"gain": 5, "discover": 2}` | How often `gain`, `discover`, `learn`, `verify`, `init` and `bypass` are run. `init` is not counted with `--show`, `--dry-run` or `--uninstall` |

### Per-tool usage

| Field | Example | Description |
|-------|---------|-------------|
| `command_stats_30d` | `[{"tool":"git","calls":100,"tokens_in":50000,"tokens_out":10000,"exec_ms":900}]` | Last 30 days, for the 20 most used tools: calls, estimated tokens before and after filtering, total run time. Every other tool is summed under `other`. See [Tool names](#tool-names) |

### Agents and hooks

| Field | Example | Description |
|-------|---------|-------------|
| `agents` | `["claude", "gemini"]` | Every AI agent with RTK installed, as a hook, a plugin or an instructions file (same names as `hook_type`). An install made for one project only (windsurf, cline, kilocode, kimi, or a copilot hook installed in one project) is seen only when RTK runs in that project |
| `is_ci` | `false` | Whether the `CI` environment variable is set (empty, `0` and `false` count as not set) |
| `hook_decisions_30d` | `{"allow":100,"ask":2,"deny":0,"defer":5}` | Last 30 days: how often the Claude Code hook rewrote a command (`allow`, `ask`) or left it alone (`deny`, `defer`). Counts only, no command |
| `hook_defers_30d` | `{"no_rewrite":4,"withheld":2,"unattestable":1,"already_rtk":0}` | Why the hook left a command alone, worked out again from the 5,000 most recent of these commands: it uses a shell construct RTK does not rewrite (`unattestable`), it already runs through RTK (`already_rtk`), RTK has a built-in filter for it but did not apply it (`withheld`: you excluded it, it is `git` inside a Claude Code worktree, or a permission rule applied), or RTK has no built-in filter for it (`no_rewrite`). Counts only |
| `hook_unrewritten_top` | `["htop:3", "other:1"]` | The programs of the `no_rewrite` commands, with their counts (max 10). See [Tool names](#tool-names) |

### Engine and pipelines

| Field | Example | Description |
|-------|---------|-------------|
| `engine_30d` | `[{"site":"hook","kind":"method","name":"cap","names":1,"calls":50,"tokens_in":90000,"tokens_out":30000}]` | Last 30 days: calls and estimated tokens before and after, per built-in compression method, per built-in pipeline and per kind of tool output (`shell`, `read`, ...). A pipeline you wrote is reported as `custom`. Rules and tasks are summed under `all`; `names` says how many distinct ones were folded into the row. `worker-spend` rows hold the tokens used by the models RTK delegated a task to, `llm-spend` rows the tokens used by the model that classifies tool output, and `recovery` rows how often an agent read hidden output back, per tool. At most the 40 busiest rows are sent; the rest are summed under `other` |
| `pipeline_status` | `{"fell_back":false,"pipeline":"rtk:default","codes":{"W004":1}}` | Only when a pipeline load in the last 30 days reported a problem: the diagnostic codes and how often each occurred. The messages, which can name a file, are not sent |

### LLM proxy

`null` when the proxy has never run on this machine.

| Field | Example | Description |
|-------|---------|-------------|
| `proxy_30d` | `[{"provider":"anthropic","family":"sonnet","requests":200,"tokens_in":900000,"tokens_saved":40000,"cost_usd":3.2,"cost_without_usd":3.4}]` | Last 30 days, per provider and model family: requests (total, failed, trimmed, routed), tokens in, out and saved, cache tokens, tokens saved per mechanism, recall calls, total latency, the time RTK's own processing added (`pipeline_us`, in microseconds, over the `pipeline_timed_requests` requests that were timed), and the estimated cost with and without RTK. The model name is reduced to a family from a fixed list (`opus`, `sonnet`, `haiku`, `fable`, `mythos`, `gpt`, `gemini`, `other`). At most the 8 busiest rows are sent; the rest are summed under `other` |

RTK reads these numbers from the proxy's local database, read-only. The proxy itself sends no telemetry.

## What is NOT collected

- Prompts, responses, transcripts or any tool output
- Session, project, client or model deployment identifiers
- Names of pipelines, rules or tasks you wrote
- Source code or file contents
- Full command lines or arguments (only tool names like "git", "cargo")
- Names of your own scripts, internal tools or aliases (see [Tool names](#tool-names))
- File paths or directory structures
- Secrets, API keys, or environment variable values
- Repository names or URLs
- Personally identifiable information
- IP addresses (not stored in telemetry pings; stored temporarily in erasure audit log for accountability, anonymized after 6 months)

## Consent

Telemetry requires explicit opt-in consent (GDPR Art. 6, 7). Consent is requested by `rtk init` (project or `--global`, whichever agents you set up), as the last setup question, or via `rtk telemetry enable`. `rtk init` asks only when stdin is a terminal, never with `--dry-run` or `RTK_TELEMETRY_DISABLED=1`, and only while you have no answer. Without consent, no data is sent.

If you agreed with an earlier version of RTK, when the ping held fewer fields, your choice still stands and covers the fields listed on this page. The next time you run `rtk init` in a terminal, it asks you once more; the answer you give then replaces the earlier one. That question needs an explicit `y` or `n`: pressing Enter alone does not change your choice.

```bash
rtk telemetry status     # Check current consent state
rtk telemetry enable     # Give consent (interactive prompt)
rtk telemetry disable    # Withdraw consent
rtk telemetry forget     # Withdraw consent + delete local data + request server erasure
```

Environment variable override (blocks telemetry regardless of consent):
```bash
export RTK_TELEMETRY_DISABLED=1
```

## Retention Policy

- **Server-side**: telemetry records are retained for a maximum of **12 months**, then automatically purged.
- **Server-side (erasure log)**: IP addresses in the erasure audit log are **anonymized after 6 months** (GDPR — IP is personal data).
- **Client-side**: the local SQLite database (`~/.local/share/rtk/history.db`) retains data for **90 days** by default (configurable via `tracking.history_days` in `config.toml`). Deleted entirely by `rtk telemetry forget`.

## Your Rights (GDPR)

Under the EU General Data Protection Regulation, you have the right to:

- **Access** your data: `rtk telemetry status` shows your device hash; the telemetry payload is fully documented above.
- **Rectification**: since data is anonymous and aggregate, rectification is not applicable.
- **Erasure** (Art. 17): run `rtk telemetry forget` to delete local data and send an erasure request to the server. Alternatively, email contact@rtk-ai.app with your device hash.
- **Restriction of processing**: `rtk telemetry disable` stops all data collection immediately.
- **Portability**: the local SQLite database at `~/.local/share/rtk/history.db` contains all locally stored data.
- **Objection**: `rtk telemetry disable` or `export RTK_TELEMETRY_DISABLED=1`.

## Erasure Procedure

Stop other RTK commands before erasure, and do not replace the configured store or its directory while cleanup runs. Cleanup checks for active SQLite writers but is not an interprocess deletion barrier.

1. Run `rtk telemetry forget` — this disables telemetry, deletes your device salt, ping marker, local tracking database (`history.db`), recall database (including SQLite sidecars), and legacy/posthook tee logs, then sends an erasure request to the server.
2. If the server is unreachable, the CLI prints your full device hash and fallback instructions to email contact@rtk-ai.app for manual erasure.
3. You can also email contact@rtk-ai.app directly to request manual erasure.

Recovery cleanup uses `RTK_RECALL_DB` / `[retriever].database_path` and `RTK_TEE_DIR` / `[retriever].tee_directory` (including migrated `[tee].directory`), falling back to the standard recall database and tee directory. Both backends are cleared regardless of the current recovery mode or disable switches. Missing files are harmless. Cleanup removes top-level tee files named `<epoch>_<sanitized-slug>.log` and files matching `<epoch-ms>_<pid>-<sequence>_<sanitized-slug>.log` directly inside the `posthook` subdirectory. Unrelated files and other subdirectories are preserved. File symlinks and symlinked tee or `posthook` directories are refused and cleanup failures return a nonzero exit status.

If the configuration cannot be read or parsed, RTK still attempts to erase the device salt, ping marker and default tracking history and to request server erasure. It skips recovery cleanup and exits with an error. Fix the configuration and rerun `rtk telemetry forget`. If only saving consent fails, RTK warns and continues cleaning both stores using the paths it already read.

Future commands can store output again. Run `rtk config recall disabled` to disable recovery.

## Data Handling

- All communications use HTTPS (TLS)
- Data is used exclusively for RTK product improvement
- No data is sold or shared with third parties
- Aggregate statistics may be published
