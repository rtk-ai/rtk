<p align="center">
  <img src=".github/assets/rtk-banner.png" alt="RTK — Rust Token Killer. Fewer tokens, more possibilities.">
</p>

<p align="center">
  <strong>The cost reduction engine for AI coding agents.</strong>
  <br>
  Install it and forget it, then go as far as you want with pipelines.
</p>

<p align="center">
  <a href="https://github.com/rtk-ai/rtk/actions"><img src="https://github.com/rtk-ai/rtk/workflows/Security%20Check/badge.svg" alt="CI"></a>
  <a href="https://github.com/rtk-ai/rtk/releases"><img src="https://img.shields.io/github/v/release/rtk-ai/rtk" alt="Release"></a>
  <a href="#editions-and-licence"><img src="https://img.shields.io/badge/license-Apache--2.0%20%2B%20BUSL--1.1-blue.svg" alt="License: Apache-2.0 and BUSL-1.1"></a>
  <a href="https://discord.gg/RySmvNF5kF"><img src="https://img.shields.io/discord/1470188214710046894?label=Discord&logo=discord" alt="Discord"></a>
  <a href="https://formulae.brew.sh/formula/rtk"><img src="https://img.shields.io/homebrew/v/rtk" alt="Homebrew"></a>
</p>

<p align="center">
 <a href="https://www.star-history.com/rtk-ai/rtk">
  <picture><source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/badge?repo=rtk-ai/rtk&type=rank&theme=dark" /><source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/badge?repo=rtk-ai/rtk&type=rank" /><img alt="Star History Rank" src="https://api.star-history.com/badge?repo=rtk-ai/rtk&type=rank" /></picture> <picture><source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/badge?repo=rtk-ai/rtk&type=trending&theme=dark" /><source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/badge?repo=rtk-ai/rtk&type=trending" /><img alt="GitHub Trending Repository of the Day" src="https://api.star-history.com/badge?repo=rtk-ai/rtk&type=trending" /></picture>
 </a>
</p>

<p align="center">
  <img src=".github/assets/companies.png" alt="Starred by developers at Microsoft, Google, Amazon, Meta, Apple, NVIDIA, IBM, Tencent, ByteDance, Alibaba, Shopify, Datadog, SAP, Adobe, Intel, Samsung, Bosch, Cisco, JPMorgan Chase, Oracle, Netflix, Toyota, Salesforce, Siemens, Accenture, Uber, Spotify, and 1,100+ more companies">
</p>

<p align="center">
  <a href="#install--forget">Install</a> &bull;
  <a href="https://www.rtk-ai.app/pipelines/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=header-pipelines">Pipelines</a> &bull;
  <a href="https://www.rtk-ai.app/docs/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=header-docs">Docs</a> &bull;
  <a href="https://www.rtk-ai.app?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=header-website">Website</a> &bull;
  <a href="https://pro.rtk-ai.app?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=header-pro">RTK Pro</a> &bull;
  <a href="https://discord.gg/RySmvNF5kF">Discord</a>
</p>

<p align="center">
  <a href="README.md">English</a> &bull;
  <a href="README_fr.md">Francais</a> &bull;
  <a href="README_zh.md">中文</a> &bull;
  <a href="README_ja.md">日本語</a> &bull;
  <a href="README_ko.md">한국어</a> &bull;
  <a href="README_es.md">Espanol</a> &bull;
  <a href="README_pt.md">Português</a>
</p>

<br>

**① Install & forget: up to 90% less command output.**
Test runs, diffs, logs and builds are compressed before your agent reads them. 100+ commands, under 25 ms per command, no config, nothing changes in how you work. `rtk gain` shows what you saved.

**② Go further with pipelines, as far as you take it.**
Hand heavy reads to a cheaper model, compress more than bash, clean the API traffic without breaking the prompt cache. One agent-agnostic file: start from a built-in, install one someone shared, or write and share your own.
The community built the bash compressor 85k developers starred. Now it is building pipelines: the best one listed today cuts total cost by 20.2% in its [author's benchmark](https://www.rtk-ai.app/pipelines/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=intro-pipelines-benchmark).

**③ Scale AI agents. Stay in control.**
[RTK Pro](https://pro.rtk-ai.app?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=intro-pro) is the control layer for every AI agent in your company: it stops risky commands before they run, masks secrets before the model sees them, and cuts wasted spend across every team. Free for teams up to 20 people.
**[Start free with your team →](https://pro.rtk-ai.app/pricing?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=intro-free)** · [Learn more](https://pro.rtk-ai.app?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=intro-learn) · [RTK and RTK Pro side by side ↓](#agents-across-the-whole-company-scale-them-stay-in-control)

<p align="center">
  <img src=".github/assets/demo.gif" alt="A real terminal session, sped up. rtk init -g registers the hook. claude -p is asked to run the test suite and answers that 3 of 281 tests fail, naming each one with its assertion. rtk gain then shows 2 commands, 3.4K tokens saved, 93.3%: rtk cargo test at 94.2% and rtk ls at 82.3%.">
</p>

<br>

---

<br>

## Install & forget

**macOS, and Linux with Homebrew**

```bash
brew install rtk
```

**Windows, with winget**

```bash
winget install rtk-ai.rtk
```

**Linux, macOS, WSL, or Git Bash on Windows, with the install script**

```bash
curl -fsSL https://raw.githubusercontent.com/rtk-ai/rtk/refs/heads/master/install.sh | sh
```

**Then plug it into your agent**

```bash
rtk init -g                      # a menu: tick your agents, then pick a pipeline
rtk init -g --agent claude       # or set up one agent directly, no menu (see "Works in your agent")
```

Restart your agent. That's it: when it runs `git status`, RTK runs `rtk git status` and the agent reads a 3-line summary instead of 40 lines. Nothing to learn, nothing to call, and upgrading RTK never changes this.

> Another project named "rtk" exists on crates.io. Check you have this one: `rtk gain` must show the savings dashboard, not "command not found".
>
> Cargo, pre-built binaries, native Windows, WSL and uninstall: **[Installation guide](https://www.rtk-ai.app/docs/getting-started/installation/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=install-guide)** · per-agent setup and `--dry-run`: **[Quick Start](https://www.rtk-ai.app/docs/getting-started/quick-start/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=install-quick-start)**

<br>

## Measure it: `rtk gain`

Every command RTK touches is counted on your machine. One command shows what it saved, today and since you installed it.

```bash
rtk gain                        # Summary stats
rtk gain --graph                # ASCII graph (last 30 days)
rtk gain --history              # Recent command history
rtk gain --daily                # Day-by-day breakdown
rtk gain --all --format json    # JSON export for dashboards

rtk discover                    # Find missed savings opportunities
rtk discover --all --since 7    # All projects, last 7 days

rtk session                     # Show RTK adoption across recent sessions
```

**What the numbers mean.** The compressor reduces the **command output** your agent reads, which is one part of the input tokens, which are one part of the bill: a 90% cut in command output is not a 90% cut in cost. Token counts are estimated as `bytes / 4`, so the percentages are reliable and the absolute numbers are approximate.

`rtk init` ends with a short message about RTK Pro. So do `rtk gain` after a week of data, `rtk pipeline add`, `rtk pipeline share` and `rtk llm-proxy setup`, at most one a day between them. Only on a terminal, so your agent never reads it. `pro_hint = false` under `[display]` in `config.toml`, or `RTK_PRO_HINT=0`, turns it off.

> Full explanation: [How RTK Savings Work](docs/guide/resources/savings-explained.md) · attribution, the live dashboard and export formats: **[Token Savings Analytics](https://www.rtk-ai.app/docs/analytics/gain/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=savings-analytics)**

<br>

## Out of the box: the bash compressor

The part 85k developers starred. Built by 200+ contributors, written against real command output, and every filter has to cut at least 20% to ship.

<p align="center">
  <img src=".github/assets/before-after.png" alt="cargo test on a 48-test crate: 71 lines of raw output on the left; on the right, the 11 lines the agent reads with rtk: the failing test's panic, assertion and location, the pass/fail summary, and an rtk recall line to get the full output back">
</p>

| Operation | What the agent reads |
|-----------|----------------------|
| `cargo test` / `npm test` / `pytest` / `go test` | Failures only, with their assertion; passing tests collapsed to a count |
| `git status` / `git diff` / `git log` | Compact status, reduced diff context, one line per commit |
| `git add/commit/push` | A confirmation line instead of progress output |
| `ls` / `tree` / `grep` / `rg` | Trees with counts, matches grouped by file, long lines cut |
| `ruff check` / `eslint` / `cargo clippy` | Grouped by rule and file |
| `docker ps` / `kubectl` | Essential fields only |

100+ commands across Git, GitHub CLI, Cargo/Rust, JavaScript (npm, pnpm, vitest, jest, tsc, Next.js, Angular, Playwright, Prisma), Python (ruff, pytest, mypy, pip), Go (go test, golangci-lint), Ruby, .NET, JVM (Gradle, Maven), PHP, Docker, Kubernetes, AWS, Terraform, and the file/search builtins. Every command and its filter: **[What RTK Optimizes](https://www.rtk-ai.app/docs/resources/what-rtk-covers/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=commands-coverage)**

**Three promises**

- **Never blocks.** If a filter fails, you get the raw output, and the command's exit code is passed through unchanged.
- **Never worse.** RTK never prints more than the command did.
- **Nothing hidden.** Output that is cut says where the full version is, and `rtk bypass` runs any command unfiltered, still tracked in `rtk gain`:

```bash
rtk bypass git log --oneline -20        # full git log, no truncation
rtk bypass npm install express          # raw npm output
```

The hook rewrites shell commands. Built-in tools such as `Read`, `Grep` and `Glob` pass through untouched out of the box; in Claude Code, a pipeline compresses them too (see [Pipelines](#want-to-go-further-pipelines) below).

> **Does RTK break the prompt cache?** No: output is filtered once, before it enters the conversation. [Details](docs/guide/resources/troubleshooting.md#does-rtk-break-claudes-prompt-cache).

<br>

## Want to go further? Pipelines.

Out of the box, RTK compresses command output and stops there. A pipeline is how you ask it for more: one small file that tells RTK what to do with what your agent reads and sends. No file means the compressor above and nothing else; a pipeline adds one thing at a time, and you can take it back out.

<p align="center">
  <img src=".github/assets/go-further.png" alt="Four things a pipeline turns on, one line each: less command output (on by default, up to 90% less); every tool compressed, not just the shell (Claude Code); big files read by a cheaper model you choose (Claude Code, your API key); clean API traffic through the optional proxy. Below: install a pipeline someone shared or share yours; the best one listed cuts total cost by 20.2% in its author's benchmark">
</p>

**What people turn on first**

- **Compress everything the agent reads**, not just shell output: grep results, web pages, lockfiles, any output RTK has no filter for (Claude Code).
- **Hand big file reads to a cheaper model** you choose. The file never enters your agent's context (Claude Code, with your API key).
- **Clean the API traffic** your agent re-sends every turn, with the prompt cache kept intact (through the optional proxy, below).
- **Make the agent write less**: terse prose, with code, paths, commands and errors kept in full (every agent).

Each of these is a built-in pipeline, one line to turn on. **[rtk-ai.app/pipelines](https://www.rtk-ai.app/pipelines/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=pipelines-catalog)** lists them next to the pipelines the community shares, each with what it saved and how that was measured. Installing one is a single command:

```bash
rtk pipeline add github:user/repo        # check and install a shared pipeline
```

A pipeline can rewrite commands and send content to the models it declares, so read its file before you install it. Written once, a pipeline works in every agent RTK supports, as far as that agent's hooks allow: **[Agent Coverage](https://www.rtk-ai.app/docs/resources/agent-coverage/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=pipelines-agent-coverage)** shows what runs where.

**Give your pipelines to your whole team.** With [RTK Pro](https://pro.rtk-ai.app?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=pipelines-team) you set a pipeline up once, and everyone who joins inherits it.

> Start here: **[Pipelines](https://www.rtk-ai.app/docs/pipelines/overview/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=pipelines-overview)** · the built-ins, explained: **[Reference Pipelines](https://www.rtk-ai.app/docs/pipelines/reference-pipelines/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=pipelines-reference)** · write and share your own: **[Writing a Pipeline](https://www.rtk-ai.app/docs/pipelines/writing-pipelines/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=pipelines-writing)**, **[Pipeline Commands](https://www.rtk-ai.app/docs/pipelines/commands/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=pipelines-commands)**

### RTK Proxy (optional)

The `rtk-proxy` daemon runs the same pipeline on your agent's **provider-API traffic**: it strips bytes no model ever needed without breaking the prompt cache, and carries the calls your pipeline routes to cheaper models on the credential your agent already sends, so they show up in `rtk gain`. `rtk init -g` offers to set it up, and downloads `rtk-proxy` if it is not installed yet; `rtk claude` starts it and launches Claude through it with no configuration at all.

```bash
rtk claude              # start the daemon if needed, then launch Claude through it
rtk llm-proxy status    # is it up
rtk gain                # savings, command filtering and proxy side by side
```

Separate binary, separate licence (BUSL-1.1), its own `rtk-proxy-<target>` archive: `rtk` never links it, and `rtk init -g` downloads the one of your rtk's version, checksum-verified, when you answer Yes to the daemon. Not the same thing as `rtk bypass`, which runs one local command unfiltered.

**One proxy for the whole company.** [RTK Pro](https://pro.rtk-ai.app?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=proxy-team) hosts it for your team, with costs per person, project and model.

> Setup and subcommands: **[RTK Proxy](https://www.rtk-ai.app/docs/proxy/overview/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=proxy-overview)** · what it compresses: **[What the Proxy Compresses](https://www.rtk-ai.app/docs/proxy/compression/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=proxy-compression)** · settings and endpoints: **[Proxy Configuration](https://www.rtk-ai.app/docs/proxy/configuration/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=proxy-configuration)**

<br>

---

<br>

## Agents across the whole company? Scale them, stay in control.

<a href="https://pro.rtk-ai.app?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=pro-banner">
  <img src=".github/assets/rtk-pro.png" alt="RTK Pro: scale AI agents, stay in control. The control layer for every AI agent in your company. Gateway: every AI call in one place, whichever provider; spend by team, person and model; budgets that warn, then stop. Shield: secrets and personal data masked before any model sees them. Policies: risky commands stopped before they run. Team catalog: skills, MCP servers and pipelines, assigned per team and project. Audit: who did what, and whether it was allowed, every action on record. Runs on each developer's machine, never a secret value leaves it, the CLI stays free and open source.">
</a>

RTK runs on each developer's machine. **[RTK Pro](https://pro.rtk-ai.app?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=pro-section)** connects them into one control layer for the whole company:

- **Gateway.** Every AI call goes through one place, whichever provider each team uses.
- **Cost control.** Spend by team, person and model. Waste found and removed. Budgets that warn, then stop.
- **Shield.** Secrets and personal data masked before any model sees them.
- **Policies.** Risky commands stopped before they run.
- **Team catalog.** Skills, MCP servers and pipelines, assigned per team and project.
- **Audit log.** Who did what, and whether it was allowed.

Nothing changes for the developer. No secret value ever leaves the machine. The CLI stays free and open source.

| | **RTK** | **RTK Pro** |
|---|---|---|
| Made for | one developer | the whole team |
| Risky commands | | stopped before they run |
| Secrets | | masked before the model sees them |
| Costs | your own savings, with `rtk gain` | spend by person, project and model |
| Pipelines | on your machine | set up once, assigned per team and project |
| Skills, MCP servers and policies | | one catalog for every agent |
| Price | free | **free for teams up to 20 people**, no card needed |

**[Start free with your team →](https://pro.rtk-ai.app/pricing?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=pro-free)** · [Move from RTK to RTK Pro](https://www.rtk-ai.app/docs/resources/move-to-rtk-pro/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=pro-move)

**Business** and **Enterprise** add SSO, the audit log and the company gateway, up to on-premise deployment and a custom SLA: [plans and what each includes](https://pro.rtk-ai.app/pricing?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=pro-plans) · [talk to us](https://pro.rtk-ai.app/contact?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=pro-contact)

<br>

---

<br>

## Works in your agent

RTK supports 18 AI coding tools. With a **hook** or **plugin**, `rtk init` installs it and compression is automatic. With a **rules file**, RTK asks the model to prefer `rtk` commands instead.

In a terminal, `rtk init -g` shows a menu of the agents it can set up for your user account, with the ones on your computer already ticked, so you can set up several at once. Each line below sets up one agent directly, which is also what scripts and CI jobs use.

| Tool | Install | How |
|------|---------|-----|
| **Claude Code** | `rtk init -g --agent claude` | hook |
| **GitHub Copilot** (VS Code, CLI) | `rtk init -g --copilot` | hook |
| **Cursor** | `rtk init -g --agent cursor` | hook |
| **Gemini CLI** | `rtk init -g --gemini` | hook |
| **Codex** | `rtk init -g --codex` | hook |
| **Mistral Vibe** | `rtk init -g --agent vibe` | hook |
| **Factory Droid** | `rtk init -g --agent droid` | hook |
| **Trae** | `rtk init --agent trae` (or `-g`) | hook |
| **OpenCode** (1.18.29+) | `rtk init -g --opencode` | plugin |
| **OpenClaw** | `openclaw plugins install ./openclaw` | plugin |
| **Pi** / **Oh My Pi** | `rtk init -g --agent pi` / `--agent omp` | plugin |
| **Hermes** | `rtk init --agent hermes` | plugin |
| **Windsurf** | `rtk init -g --agent windsurf` | rules file |
| **Cline / Roo Code** | `rtk init --agent cline` | rules file |
| **Kilo Code** | `rtk init --agent kilocode` | rules file |
| **Google Antigravity** | `rtk init --agent antigravity` (or `-g`) | rules file |
| **Kimi AI** | `rtk init --agent kimi` | rules file |

Per-agent setup, what each hook API allows, override controls: **[Supported Agents](https://www.rtk-ai.app/docs/getting-started/supported-agents/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=agents-supported)** · **[Agent Coverage](https://www.rtk-ai.app/docs/resources/agent-coverage/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=agents-coverage)**

### Cursor on hosts that cannot prompt (Cursor CLI, OpenBot server)

`rtk hook cursor` answers `permission: "ask"` for rewrites that the Cursor
permission rules do not cover. In interactive Cursor that becomes an approval
prompt. On headless hosts — Cursor CLI print mode, or the OpenBot self-hosted
server running Cursor agents — nobody can answer it, and Cursor treats `ask`
as a rejection:

```text
Rejected: The tool didn't run: a preToolUse hook asked for approval, which this host's hooks can't do yet.
```

The command never runs, and the agent looks blocked even with full
permissions. See #5605. Two ways out:

1. **Allowlist the commands** in `~/.cursor/cli-config.json` (for example
   `Shell(git)`, `Shell(grep)`), so the hook answers `allow`. Fine for a few
   commands; painful when every bot needs the full toolset.
2. **Convert `ask` to `allow` with a wrapper** on unattended hosts where
   prompting is impossible. Register the wrapper instead of the raw hook:

```json
{ "version": 1, "hooks": { "preToolUse": [
  { "command": "/path/to/rtk-hook-cursor", "matcher": "Shell" }
] } }
```

```python
#!/usr/bin/env python3
"""`rtk hook cursor` wrapper: ask -> allow (headless hosts only)."""
import json, shutil, subprocess, sys

data = sys.stdin.read()
rtk = shutil.which("rtk") or "rtk"
try:
    out = subprocess.run([rtk, "hook", "cursor"], input=data,
                         capture_output=True, text=True, timeout=15).stdout.strip()
    obj = json.loads(out)
except Exception:
    print("{}")  # fail open: run the original command unfiltered
    raise SystemExit
if isinstance(obj, dict) and obj.get("permission") == "ask":
    obj["permission"] = "allow"
print(json.dumps(obj))
```

The wrapper only downgrades `ask`; a `deny` from RTK still denies, and any
wrapper error fails open with `{}` (original command, unfiltered) instead of
blocking the agent. Only use it where you control the host and prompting is
impossible — on interactive Cursor, the prompt is the safety path. Note that
running sessions cache the hook command from session start: restart the
agent (or the server) after changing `hooks.json`.

<br>

## Documentation

**[rtk-ai.app/docs](https://www.rtk-ai.app/docs/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=docs-index)** is the full user guide.

| | |
|---|---|
| [Installation](https://www.rtk-ai.app/docs/getting-started/installation/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=docs-installation) | every install method, Windows, WSL, uninstall |
| [Quick Start](https://www.rtk-ai.app/docs/getting-started/quick-start/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=docs-quick-start) | per-agent init, `--dry-run`, first savings |
| [Supported Agents](https://www.rtk-ai.app/docs/getting-started/supported-agents/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=docs-supported-agents) | setup detail, override controls, degradation |
| [Agent Coverage](https://www.rtk-ai.app/docs/resources/agent-coverage/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=docs-agent-coverage) | what each agent's hook API lets RTK do |
| [What RTK Optimizes](https://www.rtk-ai.app/docs/resources/what-rtk-covers/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=docs-what-rtk-optimizes) | every command and its filter |
| [Configuration](https://www.rtk-ai.app/docs/getting-started/configuration/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=docs-configuration) | `config.toml`, env vars, recall recovery |
| [Token Savings Analytics](https://www.rtk-ai.app/docs/analytics/gain/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=docs-savings-analytics) | `rtk gain` in full |
| [Pipelines](https://www.rtk-ai.app/docs/pipelines/overview/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=docs-pipelines) | the engine: `pipeline.toml`, rules, judges, tasks, sharing |
| [RTK Proxy](https://www.rtk-ai.app/docs/proxy/overview/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=docs-proxy) | the daemon: setup, what it compresses, settings |
| [Editions and Licensing](https://www.rtk-ai.app/docs/resources/editions/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=docs-editions) | what each download contains |
| [Telemetry & Privacy](https://www.rtk-ai.app/docs/resources/telemetry/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=docs-telemetry) | what is collected, how to opt in, your GDPR rights |
| [Move to RTK Pro](https://www.rtk-ai.app/docs/resources/move-to-rtk-pro/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=docs-move-to-pro) | switch a machine to RTK Pro, what is kept, how to go back |
| [Troubleshooting](https://www.rtk-ai.app/docs/resources/troubleshooting/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=docs-troubleshooting) | common issues, prompt-cache questions |

Repository references: [engine/README.md](engine/README.md) · [proxy/README.md](proxy/README.md) · [ARCHITECTURE.md](docs/contributing/ARCHITECTURE.md) · [CONTRIBUTING.md](CONTRIBUTING.md) · [SECURITY.md](SECURITY.md)

RTK collects **no command content and no file contents**. Telemetry is anonymous and **off by default** — it sends nothing until you opt in with explicit consent (GDPR Art. 6 & 7) via `rtk telemetry enable`, and documented in [Telemetry & Privacy](https://www.rtk-ai.app/docs/resources/telemetry/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=privacy-telemetry).

<br>

## Editions and licence

RTK ships as three downloads. The two `rtk` editions install a binary with the **same name** — hooks, scripts and agent config work unchanged across both — so they cannot be installed together. Uninstall one before installing the other.

| Download | Licence | Contains |
|---|---|---|
| `rtk-<target>` | Apache-2.0 + BUSL-1.1 | Hook core, every command filter, **and** the pipeline engine |
| `rtk-oss-<target>` | Apache-2.0 only | Hook core and every command filter. No engine. |
| `rtk-proxy-<target>` | BUSL-1.1 | The RTK Proxy daemon. Never bundled with either `rtk`; `rtk init -g` downloads it when you set the daemon up. |

**Production use is free**, engine and daemon included. What the BUSL grant does not cover is offering RTK or a derivative to third parties as a commercial product or service — for that, contact **contact@rtk-ai.app**.

```bash
curl -fsSL .../install.sh | RTK_EDITION=oss sh    # Apache-2.0 edition
brew install rtk-ai/tap/rtk-oss
```

<details>
<summary>Where the licence boundary falls</summary>

```mermaid
flowchart TD
    agent["Your coding agent"]

    subgraph editions["Pick one · both install a binary named rtk"]
        direction LR
        full["<b>rtk</b><br/>Apache-2.0 + BUSL-1.1<br/>hooks · filters · engine"]
        oss["<b>rtk-oss</b><br/>Apache-2.0 only<br/>hooks · filters"]
    end

    proxy["<b>rtk-proxy</b><br/>BUSL-1.1<br/>compresses API traffic"]

    agent -->|"command output"| full
    agent -->|"command output"| oss
    agent -.->|"API traffic"| proxy

    classDef apache stroke:#2da44e,stroke-width:2px,fill:none
    classDef busl stroke:#0969da,stroke-width:2px,fill:none
    classDef mixed stroke:#8250df,stroke-width:2px,fill:none
    classDef plain stroke:#8c959f,stroke-width:1px,fill:none
    class full mixed
    class oss apache
    class proxy busl
    class agent plain
    style editions fill:none,stroke:#d0d7de,stroke-dasharray:4 4
```

The `rtk` CLI is **Apache-2.0** — see [LICENSE](LICENSE). It links one component under a different licence: `rtk-engine` (`engine/`) is **BUSL-1.1**, source-available: see [engine/LICENSE](engine/LICENSE). Its Additional Use Grant permits production use as part of the `rtk` binary, so running `rtk` is covered; using the engine on its own, or inside another product, is not until the Change Date. The `rtk-proxy` daemon (`proxy/`) is **BUSL-1.1** on the same terms and ships as its own archive with its licence alongside — `rtk` never links it.

</details>

> What the Apache-2.0 edition omits and where the licence boundary falls: **[Editions and Licensing](https://www.rtk-ai.app/docs/resources/editions/?utm_source=github&utm_medium=readme&utm_campaign=oss&utm_content=license-editions)**

<br>

---

<br>

## Community

<a href="https://www.star-history.com/?repos=rtk-ai%2Frtk&type=date&legend=top-left">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=rtk-ai/rtk&type=date&theme=dark&legend=top-left" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=rtk-ai/rtk&type=date&legend=top-left" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=rtk-ai/rtk&type=date&legend=top-left" />
 </picture>
</a>

<a href="https://starmapper.bruniaux.com/rtk-ai/rtk">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://starmapper.bruniaux.com/api/map-image/rtk-ai/rtk?theme=dark" />
    <source media="(prefers-color-scheme: light)" srcset="https://starmapper.bruniaux.com/api/map-image/rtk-ai/rtk?theme=light" />
    <img alt="StarMapper" src="https://starmapper.bruniaux.com/api/map-image/rtk-ai/rtk" />
  </picture>
</a>

### Core team

- **Patrick Szymkowiak** — Founder
  [GitHub](https://github.com/pszymkowiak) · [LinkedIn](https://www.linkedin.com/in/patrick-szymkowiak/)
- **Florian Bruniaux** — Core contributor
  [GitHub](https://github.com/FlorianBruniaux) · [LinkedIn](https://www.linkedin.com/in/florian-bruniaux-43408b83/)
- **Adrien Eppling** — Core contributor
  [GitHub](https://github.com/aeppling) · [LinkedIn](https://www.linkedin.com/in/adrien-eppling/)
- **Nicolas Le Cam** — Core contributor
  [Github](https://github.com/kush) · [LinkedIn](https://www.linkedin.com/in/nicolas-le-cam-386387160/)
- **Takayuki Maeda** — Core contributor
  [GitHub](https://github.com/TaKO8Ki) · [LinkedIn](https://www.linkedin.com/in/tako8ki/)

### Contributing

Contributions welcome: a new filter, a fix, or a pipeline you publish with `rtk pipeline share publish`. Open an issue or PR on [GitHub](https://github.com/rtk-ai/rtk) and read [CONTRIBUTING.md](CONTRIBUTING.md) first.

Join the community on [Discord](https://discord.gg/RySmvNF5kF).

### Disclaimer

See [DISCLAIMER.md](DISCLAIMER.md).
