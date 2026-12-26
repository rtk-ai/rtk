# Telemetry

RTK collects anonymous, aggregate usage metrics once per day to help improve the product. Telemetry is **disabled by default** and requires explicit consent during `rtk init` or `rtk telemetry enable`.

## Data Collector

**Entity**: `RTK AI Labs`
**Contact**: contact@rtk-ai.app

## Why we collect telemetry

RTK supports 100+ commands across 15+ ecosystems. Without telemetry, we have no way to know:

- Which commands are used most and need the best filters
- Which filters are underperforming and need improvement
- Which ecosystems to prioritize for new filter development
- How much value RTK delivers to users (token savings in $ terms)
- Whether users stay engaged over time or churn after trying RTK

This data directly drives our roadmap. For example, if telemetry shows that 40% of users run Python commands but only 10% of our filters cover Python, we know where to invest next.

## How it works

1. **Once per day** (23-hour interval), RTK sends a single HTTPS POST to our telemetry endpoint
2. The ping runs in a **background thread** and never blocks the CLI (2-second timeout)
3. A marker file prevents duplicate pings within the interval
4. If the server is unreachable, the ping is silently dropped — no retries, no queue

**Source code**: [`src/core/telemetry.rs`](../src/core/telemetry.rs)

## What is collected

### Identity (anonymous)

| Field | Example | Purpose |
|-------|---------|---------|
| `device_hash` | `a3f8c9...` (64 hex chars) | Count unique installations. SHA-256 of a per-device random salt stored locally (`~/.local/share/rtk/.device_salt`). Not reversible. No hostname or username included. |

### Environment

| Field | Example | Purpose |
|-------|---------|---------|
| `version` | `0.34.1` | Track adoption of new versions |
| `os` | `macos` | Know which platforms to support and test |
| `arch` | `aarch64` | Prioritize ARM vs x86 builds |
| `install_method` | `homebrew` | Understand distribution channels (homebrew/cargo/script/nix/other) |

### Usage volume

| Field | Example | Purpose |
|-------|---------|---------|
| `commands_24h` | `142` | Daily activity level |
| `commands_total` | `32888` | Lifetime usage — segment light vs heavy users |
| `top_commands` | `["git", "cargo", "other"]` | Most popular tools (names only, max 5). Names come from the public list in `src/core/telemetry.rs`; any other program is reported as `other` |
| `tokens_saved_24h` | `450000` | Daily value delivered |
| `tokens_saved_total` | `96500000` | Lifetime value delivered |
| `savings_pct` | `72.5` | Overall effectiveness |

### Quality (filter improvement)

| Field | Example | Purpose |
|-------|---------|---------|
| `passthrough_top` | `["make:15", "other:8"]` | Top 5 programs with 0% savings — these need filters. Same public list; any other program is counted together as `other` |
| `parse_failures_24h` | `3` | How often RTK's own command parser rejected an `rtk <command>` line and the fallback took it (`run_fallback`): a TOML filter when one matches, the unfiltered command otherwise. It counts tools without a built-in filter as well as flags a built-in filter does not know |
| `parse_failures_30d` | `{"total":3,"recovered":3,"top":["pnpm:3"]}` | 30-day rows of `parse_failures`: how many (`total`), how many where the fallback could start the command (`recovered`), and for which tools (max 5, public list) — which parser breaks most |
| `low_savings_commands` | `["rtk docker ps:25%"]` | Commands with weighted savings rate <30%, net-negative ones included — filters to improve. Rate is `SUM(saved)/SUM(input)` over every call of the command, the same figure as the `rtk gain` By Command table, so high-volume calls are not diluted by passthrough calls. Exact 0% is left to `passthrough_top`. A command whose tool is not on the public list is left out, and a subcommand that is not on it is dropped. |
| `avg_savings_per_command` | `68.5` | Unweighted average across distinct command names (each filter counts once regardless of invocation volume). Each command's individual rate is weighted by volume before the outer average; commands that never had any input are skipped. |
| `recall_mode` | `sqlite` | Which recovery mode is active (`sqlite`/`tee`/`disabled`) |
| `recall_stats` | `[{"filter":"grep","mode":"sqlite","elisions":142,"recalls":9}]` | Per-filter counters: how often elided output is retrieved — calibrates filter caps. A filter name is sent only when every part of it is on the public list; anything else is folded into `other`. No hashes, no paths, no command arguments, no output content. |

### Ecosystem distribution

| Field | Example | Purpose |
|-------|---------|---------|
| `ecosystem_mix` | `{"git": 45, "cargo": 20, "js": 15}` | Category percentages — where to invest filter development |

### Retention (engagement)

| Field | Example | Purpose |
|-------|---------|---------|
| `first_seen_days` | `45` | Installation age in days |
| `active_days_30d` | `22` | Days with at least 1 command in last 30 days — measures stickiness |

### Economics

| Field | Example | Purpose |
|-------|---------|---------|
| `tokens_saved_30d` | `12000000` | 30-day token savings for trend analysis |
| `estimated_savings_usd_30d` | — | A USD value derived from the estimated tokens saved and a fixed internal constant. It is not a measured cost and does not reflect any provider's pricing |

### Adoption

| Field | Example | Purpose |
|-------|---------|---------|
| `hook_type` | `claude` | Which AI agent has RTK installed, as a hook, a plugin or an instructions file (claude/gemini/codex/cursor/vibe/opencode/antigravity/droid/trae/hermes/pi/copilot/omp/windsurf/cline/kilocode/kimi/none, or `unknown` without a home directory), from each agent's own install probe. One value: the first agent found |
| `custom_toml_filters` | `1` | Number of custom filter files in use (`.rtk/filters.toml` and the global `filters.toml`), 0 to 2 — DSL adoption |

### Configuration (user maturity)

| Field | Example | Purpose |
|-------|---------|---------|
| `has_config_toml` | `true` | Whether user has customized RTK config |
| `exclude_commands_count` | `2` | Commands excluded from rewriting — high count may indicate frustration |
| `projects_count` | `5` | Distinct project paths — multi-project = power user |

### Feature adoption

| Field | Example | Purpose |
|-------|---------|---------|
| `meta_usage` | `{"gain": 5, "discover": 2}` | How often `gain`, `discover`, `learn`, `verify`, `init` and `bypass` are run. `init` is not counted with `--show`, `--dry-run` or `--uninstall` |

### Per-tool usage

| Field | Example | Purpose |
|-------|---------|---------|
| `command_stats_30d` | `[{"tool":"git","calls":100,"tokens_in":50000,"tokens_out":10000,"exec_ms":900}]` | 30-day calls, estimated tokens before and after, and total run time for the 20 most used tools — which filters carry the savings and which are slow. Tool names come from the public list; the rest is summed under `other` |

### Agents and hooks

| Field | Example | Purpose |
|-------|---------|---------|
| `agents` | `["claude", "gemini"]` | Every agent with RTK installed (hook, plugin or instructions file; same names as `hook_type`) — multi-agent setups, which `hook_type` cannot show. Project-scoped installs (windsurf, cline, kilocode, kimi, and a copilot hook installed for one project) are seen only from inside that project |
| `is_ci` | `false` | Whether `CI` is set to anything but empty, `0` or `false` — separates automated runs from people |
| `hook_decisions_30d` | `{"allow":100,"ask":2,"deny":0,"defer":5}` | 30-day count per `HookOutcome` — how often the Claude Code hook rewrites and how often it has to leave a command alone |
| `hook_defers_30d` | `{"no_rewrite":4,"withheld":2,"unattestable":1,"already_rtk":0}` | Why a command was deferred — missing filters versus shell constructs the lexer cannot attest. `withheld` is a command RTK has a built-in rule for (`classify_command` on any part of the chain) and still left alone: the user excluded it, it is `git` inside a Claude Code worktree, a permission rule deferred it, or the rule does not take that form of the command. `no_rewrite` is what remains: no built-in rule at all. Worked out at ping time from the newest 5000 deferred rows of `hook_decisions`, with the rules of the running version, so the four counts add up to the sample size, which is below `hook_decisions_30d.defer` for a heavy user; nothing is written on the hook path |
| `hook_unrewritten_top` | `["htop:3", "other:1"]` | The programs behind `no_rewrite`, max 10 — which filters to write next. `withheld` commands are left out, since a rule already exists for them. Public list only; the rest is `other` |

### Engine and pipelines

| Field | Example | Purpose |
|-------|---------|---------|
| `engine_30d` | `[{"site":"hook","kind":"method","name":"cap","names":1,"calls":50,"tokens_in":90000,"tokens_out":30000}]` | 30-day rows of `engine_attribution` per site (`hook`/`shadow`/`task`) and kind — which method, built-in pipeline and tool-output slice saves what. Names are kept only from `ENGINE_METHODS`, `BUILTIN_PIPELINES` and `ENGINE_SUBJECTS`; a `recovery` row (an agent read hidden output back) is named `recall`, `unknown` or a word from the public list; a user pipeline is `custom`, and `rule`, `task`, `llm-spend` and `worker-spend` rows are summed under `all` with `names` as the distinct count. `worker-spend` is what a delegated task's worker model reported as input and output tokens, stored apart from the `task` row so `rtk gain` is unchanged. The 40 rows with the most calls keep their name (`ENGINE_STATS_LIMIT`); the others are summed under `other` within their site and kind |
| `pipeline_status` | `{"fell_back":false,"pipeline":"rtk:default","codes":{"W004":1}}` | Diagnostic codes of the last failed or noisy pipeline load (`pipeline-status.json`) — which mistakes people make in pipeline files. `null` on a clean load, and when the file was last written before the 30-day window. The message text is never read into the payload |

### LLM proxy

| Field | Example | Purpose |
|-------|---------|---------|
| `proxy_30d` | `[{"provider":"anthropic","family":"sonnet","requests":200,"tokens_in":900000,"tokens_saved":40000,"cost_usd":3.2,"cost_without_usd":3.4}]` | 30-day sums of `usage_records` per provider and model family, one counter per entry of `USAGE_COUNTERS` in `src/llm_proxy.rs`, plus the estimated cost with and without RTK — what the daemon saves, per mechanism and per model tier. `pipeline_us` is the time, in microseconds, the daemon spent in its own transforms before sending upstream, measured per request and stored in `usage_records`. Rows written by an older daemon hold no time, so divide by `pipeline_timed_requests`, not by `requests`. The CLI reads the proxy database read-only; the daemon sends no telemetry. `model` is reduced to a `MODEL_FAMILIES` entry; `client`, `project`, `session`, `pipeline`, `routed_from` and `saved_rules` are never selected. The 8 rows with the most requests are kept (`PROXY_STATS_LIMIT`); the others are summed into one `other`/`other` row |

### Reading the numbers

- In `command_stats_30d`, `parse_failures_30d`, `hook_decisions_30d`, `hook_defers_30d`, `hook_unrewritten_top`, `engine_30d` and `proxy_30d`, `null` means RTK had no source to read or could not read it that day (no database, a locked one, an older schema), while `0` and `[]` mean it was read and held nothing. `pipeline_status` is `null` when there is no load problem to report. The older fields make no such difference: without a database they are `0` or empty.
- Every `_30d` field is a rolling window sent again each day. Use a device's latest ping; adding the pings of several days counts the same activity again.
- `hook_decisions_30d`, `hook_defers_30d` and `hook_unrewritten_top` come from the Claude Code hook only. A device whose `agents` does not list `claude` reports zeros there.
- In `engine_30d`, a call that ran several methods is recorded under each of them with the whole call's tokens, and again under its pipeline and its slice. Take totals from the `pipeline` rows; compare `method`, `rule` and `pipeline-slice` rows only within their own kind.
- `worker-spend` holds the token counts the worker's API returned; a reply without them counts as 0 tokens.
- The row limits keep `command_stats_30d`, `engine_30d` and `proxy_30d` under 24 KB together even with the largest numbers (`the_largest_usage_tables_fit_in_a_ping`).

## What is NOT collected

- Prompts, responses, transcripts or any tool output
- Session, project, client or model deployment identifiers
- Names of pipelines, rules or tasks the user wrote
- Source code or file contents
- Full command lines or arguments (only tool names like "git", "cargo")
- Names of your own scripts, internal tools or aliases (only names on the public list are sent)
- File paths or directory structures
- Secrets, API keys, or environment variable values
- Repository names or URLs
- Personally identifiable information
- IP addresses (not stored in telemetry pings; stored temporarily in erasure audit log for accountability, anonymized after 6 months)

## Consent

Telemetry requires explicit opt-in consent (GDPR Art. 6, 7). Consent is requested by `rtk init`, as the last setup question, or via `rtk telemetry enable`. Without consent, no data is sent. Someone who agreed with an earlier version, when the ping held fewer fields, keeps that choice and it covers the fields listed here; the next `rtk init` run in a terminal asks once more (`consent_version` in `config.toml` records which question was answered), and that answer replaces the earlier one. That second question takes only an explicit `y` or `n`: Enter alone is asked again, and input that ends without an answer leaves the earlier choice in place. An answer changes only the `[telemetry]` keys of `config.toml`: the rest of the file, comments included, stays as written. A `config.toml` that is not valid TOML is never overwritten: `rtk telemetry enable` and `disable` stop with the parse error, `rtk telemetry forget` still deletes the local data and asks for erasure, and `rtk init` skips the question and says why, as it does for any `config.toml` rtk cannot load.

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

This stops telemetry only. `rtk init -g` in a terminal, `rtk init --pipeline <name>` and `rtk pipeline add` of a pinned pipeline still download the list of reviewed pipelines from `https://www.rtk-ai.app/pipelines/index.json`, to offer pipelines and tell which ones rtk-ai reviewed. That request carries no device hash and no usage data; without a network, rtk uses the copy it saved last or the one it shipped with.

## Retention Policy

- **Server-side**: telemetry records are retained for a maximum of **12 months**, then automatically purged (periodic task every 24 hours).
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

- Telemetry endpoint URL and auth token are injected at **compile time** via `option_env!()` — they are not in the source code
- All communications use HTTPS (TLS)
- Data is used exclusively for RTK product improvement
- No data is sold or shared with third parties
- Aggregate statistics may be published (e.g. "70% of RTK users are on macOS")

### Server-side Requirements

The telemetry server must implement:
- `POST /erasure` endpoint accepting `{"device_hash": "...", "action": "erasure"}`, authenticated via `X-RTK-Token`
- Automatic periodic purge of telemetry records older than 12 months
- Audit log for erasure requests (GDPR Art. 17(2) accountability) with IP anonymization after 6 months

## For contributors

The telemetry implementation lives in `src/core/telemetry.rs`. Key design decisions:

- **Fire-and-forget**: errors are silently ignored, never shown to users
- **Non-blocking**: runs in a `std::thread::spawn`, 2-second timeout
- **No async**: consistent with RTK's single-threaded design
- **Compile-time gating**: if `RTK_TELEMETRY_URL` is not set at build time, all telemetry code is dead and sends nothing (the pipeline catalog `rtk init` downloads is not telemetry and is not gated by it)
- **23-hour interval**: prevents clock-drift accumulation that a strict 24h interval would cause

When adding new fields:
1. Add the query method to `src/core/tracking.rs`
2. Build the value in a function of `src/core/telemetry.rs` that takes the query result
3. Add it to `usage_fields()`, as `null` when the source cannot be read
4. Cover it in `a_source_that_cannot_be_read_is_reported_as_null` and `a_source_that_holds_nothing_is_reported_as_zero`
5. Update this document and `docs/guide/resources/telemetry.md`
6. Ensure the field contains only **aggregate counts or names from the public list** — no raw paths, arguments, or user data. A string read from a local database is filtered through `public_tool` / `public_word` before it is sent, and the `the_payload_carries_no_private_name` test must cover the new field. A name from the engine or the proxy goes through its own fixed list (`ENGINE_METHODS`, `BUILTIN_PIPELINES`, `ENGINE_SUBJECTS`, `PROXY_PROVIDERS`, `MODEL_FAMILIES`), and `every_name_the_engine_writes_is_public` fails when the engine gains a name the list lacks
