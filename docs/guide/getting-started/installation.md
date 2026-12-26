---
title: Installation
description: Install RTK via curl, Homebrew, winget, Cargo, or from source, and verify the correct version
sidebar:
  order: 1
---

# Installation

## Name collision warning

Two unrelated projects share the name `rtk`. Make sure you install the right one:

- **Rust Token Killer** (`rtk-ai/rtk`) — this project, a token-saving CLI proxy
- **Rust Type Kit** (`reachingforthejack/rtk`) — a different tool for generating Rust types

The easiest way to verify you have the correct one: run `rtk gain`. It should display the savings dashboard. If it returns "command not found", you either have the wrong package or RTK is not installed.

## Check before installing

```bash
rtk --version   # should print: rtk x.y.z
rtk gain        # should show the savings dashboard
```

If both commands work, RTK is already installed. Skip to [Set up your agent](#set-up-your-agent).

## Quick install (Linux, macOS, or Git Bash on Windows)

```bash
curl -fsSL https://raw.githubusercontent.com/rtk-ai/rtk/master/install.sh | sh
```

Installs to `~/.local/bin`. Add it to your PATH if it is not there already:

```bash
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.bashrc   # or ~/.zshrc
```

## Homebrew (macOS and Linux)

```bash
brew install rtk-ai/tap/rtk
```

## winget (Windows)

```powershell
winget install rtk-ai.rtk
```

### Codex reports `Access is denied` after a winget upgrade

The elevated Windows sandbox runs commands under a separate local account. A
winget install or upgrade can replace `rtk.exe` without the read and execute
access that `CodexSandboxUsers` has on its package directory. The Codex hook
leaves the original command in place when it detects this mismatch.

To restore RTK filtering, run these commands in PowerShell under the account
that installed RTK. The grant applies to the executable. Check it again after
the next upgrade if filtering stops.

```powershell
$rtkExe = (Get-Command rtk.exe -CommandType Application).Source
icacls.exe $rtkExe
icacls.exe $rtkExe /grant "${env:COMPUTERNAME}\CodexSandboxUsers:(RX)"
```

## Cargo

:::caution[Name collision risk]
`cargo install rtk` may install **Rust Type Kit** instead of Rust Token Killer — two unrelated projects share the same crate name. Use the explicit Git URL to guarantee the correct package:
:::

```bash
cargo install --git https://github.com/rtk-ai/rtk --branch master rtk
```

## Pre-built binaries (Windows, Linux, macOS)

Download from [GitHub releases](https://github.com/rtk-ai/rtk/releases):

- macOS: `rtk-x86_64-apple-darwin.tar.gz` / `rtk-aarch64-apple-darwin.tar.gz`
- Linux: `rtk-x86_64-unknown-linux-musl.tar.gz` / `rtk-aarch64-unknown-linux-musl.tar.gz`
- Windows: `rtk-x86_64-pc-windows-msvc.zip`

**Windows users**: Extract the zip and place `rtk.exe` in a directory on your PATH. Run RTK from Command Prompt, PowerShell, or Windows Terminal — do not double-click the `.exe` (it prints usage and exits immediately). See [Windows](#windows) below — the hook system works natively, no WSL required.

## Apache-2.0 edition

The same `rtk` binary built without the BUSL-1.1 compression engine — the hook rewrite system and every command filter, under Apache-2.0 alone. Pick this if your policy does not allow a source-available licence in the build.

```bash
curl -fsSL https://raw.githubusercontent.com/rtk-ai/rtk/master/install.sh | RTK_EDITION=oss sh
brew install rtk-ai/tap/rtk-oss
cargo install --git https://github.com/rtk-ai/rtk --branch master rtk --no-default-features
```

Release assets are named `rtk-oss-<target>`, with `rtk-oss` Debian and RPM packages alongside. The binary is still called `rtk`, so hooks and scripts are unchanged — but the two editions conflict and cannot be installed together.

See [Editions and Licensing](../resources/editions.md) for what the edition omits and where the licence boundary falls.

## Windows

RTK works fully on native Windows. Since **v0.37.2** the auto-rewrite hook runs as a native binary command (`rtk hook claude`) — no Unix shell, bash, or jq required — so commands are rewritten transparently in Command Prompt, PowerShell, and Windows Terminal, exactly as on Linux and macOS.

### Native Windows (manual install)

Prefer [winget](#winget-windows) if you can — it handles PATH for you.

```powershell
# 1. Download and extract rtk-x86_64-pc-windows-msvc.zip from releases
# 2. Add rtk.exe to your PATH (e.g. C:\Users\<you>\.local\bin)
# 3. Set up your agents: pick them from the menu (installs the native binary hook)
rtk init -g
```

**Upgrading from an older install?** If you set RTK up before v0.37.2 you may still have the legacy `rtk-rewrite.sh` shell hook, which does need a Unix shell. Re-run `rtk init -g` to migrate to the native binary hook.

**Prerequisites**: some filters shell out to [ripgrep](https://github.com/BurntSushi/ripgrep) (`rg`). Install it and keep it on your PATH to avoid `Binary 'rg' not found on PATH` warnings:

```powershell
winget install BurntSushi.ripgrep.MSVC
```

### WSL

[WSL](https://learn.microsoft.com/en-us/windows/wsl/install) also works and behaves exactly like Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/rtk-ai/rtk/master/install.sh | sh
rtk init -g
```

| Feature | Native Windows | WSL |
|---|---|---|
| Filters (cargo, git, …) | Full | Full |
| Auto-rewrite hook | Yes (native binary) | Yes |
| `rtk init -g` | Hook mode | Hook mode |
| `rtk gain` / analytics | Full | Full |

## Verify installation

```bash
rtk --version   # rtk x.y.z
rtk gain        # savings dashboard
```

If `rtk gain` fails but `rtk --version` succeeds, you installed Rust Type Kit by mistake. Uninstall it first:

```bash
cargo uninstall rtk
```

Then reinstall using one of the methods above.

## Set up your agent

```bash
rtk init -g    # every project (recommended)
rtk init       # this project only
```

In a terminal, `rtk init` shows a menu of the agents that scope supports, with the ones it finds on this computer already ticked, or Claude Code when it finds none (space toggles, enter confirms). It then asks which [reviewed pipeline](https://www.rtk-ai.app/pipelines/) to run: with `-g` for every project, where RTK's default, `default-bash-compress`, installs nothing; without it for this project, where **Use my global setup** installs nothing. `--pipeline <name>` follows the same scope. Then it sets up each agent you picked.

For Claude Code, `-g` registers the `rtk hook claude` hook in `~/.claude/settings.json`, after asking, and writes `~/.claude/RTK.md`. A project-only setup registers the same hook in the project's `.claude/settings.local.json`, your personal settings file there (Claude Code runs the hook once when both files carry it), adds the RTK block to `./CLAUDE.md` and a `.rtk/filters.toml` template. When the repository does not already ignore `.claude/settings.local.json`, RTK adds `**/.claude/settings.local.json` to your global git excludes file, as Claude Code itself does, so the file stays out of commits.

To skip the menu, name the agent: `rtk init -g --agent claude`. Without a terminal, or in a CI job, a bare `rtk init` sets up Claude Code and says on stderr how to choose another agent. [Supported Agents](supported-agents.md) lists the line for every agent.

### Manual hook setup

By default, Claude Code uses `~/.claude/settings.json`; if `CLAUDE_CONFIG_DIR` is set, use `settings.json` in that directory instead.

Make sure `rtk` is available on your `PATH`, then add the following `PreToolUse` hook to Claude Code's `settings.json`.

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [
          {
            "type": "command",
            "command": "rtk hook claude"
          }
        ]
      }
    ]
  }
}
```

If `settings.json` already contains other settings or hooks, merge this entry into the existing file instead of replacing the file.

To preview the minimal manual hook registration without writing any files, run:

```bash
rtk init -g --hook-only --no-patch --dry-run
```

Restart Claude Code, then verify the hook registration:

```bash
rtk init --show
```

It should report `[ok] Hook: rtk hook claude (native binary command)`.

## Uninstall

```bash
rtk init -g --uninstall    # remove the Claude Code hook, RTK.md and @RTK.md, and the hook each project init added; stop and remove the rtk-proxy init downloaded
rtk init --uninstall       # this project: the hook and daemon route in .claude/settings.local.json, and the CLAUDE.md block (rtk 1.3 and older cannot remove this hook)
cargo uninstall rtk         # remove binary (if installed via Cargo)
brew uninstall rtk          # remove binary (if installed via Homebrew)
winget uninstall rtk-ai.rtk # remove binary (if installed via winget)
```

For Claude Code, `rtk init --uninstall` in a project removes what project init wrote there, and `rtk init -g --uninstall` removes the global setup. Other agents uninstall with their own line, listed in [Supported Agents](supported-agents.md).
