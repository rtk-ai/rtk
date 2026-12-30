---
title: Automatic Updates
description: How RTK tells you about a new version, keeps itself up to date when you allow it, and every way to turn both off
sidebar:
  order: 7
---

# Automatic Updates

RTK does two separate things about new versions:

- it **tells you** when one is out, however you installed it (on by default);
- it **installs** it for you, only if you said yes.

## New version notice

About once a day, RTK asks GitHub which release is the latest. It reads where `github.com/rtk-ai/rtk/releases/latest` redirects to, and sends no identifier and no usage data. When a newer one is out, it says so with the command that fits your install:

```
[rtk] v1.4.0 is out (you have 1.3.0). Upgrade: brew upgrade rtk
```

You see it, your agent's model never does:

- **in a terminal**, after `rtk --version`, `rtk gain` and `rtk init`, and in `rtk auto-update status`. When an agent runs these commands, the notice is not printed;
- **in your agent**, once per release: Claude Code, Codex, Copilot CLI, Factory Droid and Gemini CLI with a command they run, OpenCode 2.x, Mistral Vibe and Antigravity when they start (run `rtk init` again for these three if you set them up with an older rtk). Cursor, Trae, VS Code Copilot Chat and the rules-file integrations have no message that only you would see, so they show nothing.

Homebrew and winget can take a few days to offer a release after it is out. If automatic updates are on, RTK does not ask you to upgrade: it tells you once it has updated itself. It does tell you about a new major version, which it never installs on its own, and about a new release when none has been signed for 7 days, since it cannot install those.

To turn the check and the notice off, set `RTK_NO_UPDATE_CHECK=1`, or:

```toml
[update]
check = false
```

This also turns automatic updates off, since they need the check. Nothing is checked on the CI services RTK recognizes (GitHub Actions, GitLab CI and most others that set `CI`) unless you turned automatic updates on.

## Automatic updates

Automatic updates are **highly recommended**, and never start without your answer. `rtk init` asks once per computer, right before the telemetry question, with Yes already selected: press Enter to accept, or choose No. RTK keeps your answer in its data folder and never asks again. If you leave the question with Esc, nothing is recorded, updates stay off, and the next `rtk init` asks again. An `rtk init` that runs without a terminal asks nothing, so updates stay off. You can change it at any time with `rtk auto-update on` or `rtk auto-update off`.

## Who can use them

Automatic updates apply to an rtk installed with the install script (`curl … install.sh | sh`) on macOS or Linux, in a folder you own. RTK leaves alone a binary it sees another tool manages:

| Installed with | How to update |
|----------------|---------------|
| Install script (`~/.local/bin/rtk`) | automatic, if you said yes |
| Homebrew | `brew upgrade rtk` (or `rtk-oss`) |
| `cargo install`, also with `--root` | run your `cargo install` command again |
| Nix | through Nix |
| mise or asdf | through mise or asdf |
| `.deb` / `.rpm` or a system folder | your package manager |
| Windows | download the new release (automatic updates are not available yet) |

`rtk auto-update status` says which case applies to you. RTK tells these installs apart by the folder the binary is in. If another tool keeps your rtk in a folder you own and `status` does not name it, leave automatic updates off.

## What happens once a day

About once a day, an ordinary rtk command (`rtk git status`, `rtk gain`, …) starts `rtk auto-update run` as a separate background process and carries on: no command waits for it, and its output never mixes with yours. RTK installs no launchd agent, systemd unit or cron entry. Because the check comes from your own shell, it uses your `HTTPS_PROXY` settings.

The check:

1. It downloads `update.json` and `update.json.minisig` from the latest GitHub release.
2. It checks the signature against the RTK maintainers' public keys built into your rtk. A feed that is unsigned, signed by another key, older than the last one seen, or altered is refused.
3. It picks the newest release that is:
   - newer than yours, never older;
   - the same major version, so `1.x` never jumps to `2.0` on its own;
   - a stable release, not a release candidate;
   - published **at least 7 days ago**, so a bad release has time to be pulled first (the signed feed can shorten this for an urgent security fix);
   - not one you rolled back from.
4. It downloads the archive for your computer and your edition, and checks its SHA-256 against the signed feed.
5. It unpacks the archive next to your rtk, checks that the new binary runs and reports the expected version, keeps your current binary, then swaps the two in one step. If anything fails, your rtk is left as it was. So is an rtk you put there yourself while the check was running: the swap happens only if your rtk is still the version the check started from.
6. If you use the RTK proxy that `rtk init` downloaded, it is updated in the same step. The running daemon keeps serving and switches to the new binary the next time it starts.

A check that cannot reach GitHub is tried again after an hour; one that was refused (bad signature, bad checksum) after six hours.

Three cases start no check, so an update waits for the next rtk command run outside them:

- commands an agent runs in a sandbox that cannot write RTK's data folder;
- RTK's agent hooks, which run on every tool call;
- `sudo rtk …` when it keeps your home folder, so that root never takes over your files.

Nothing else is sent: the requests are plain downloads from GitHub, with no identifier and no usage data.

## When RTK tells you

Besides a new version, RTK speaks only when something happened:

- after an update, once: `rtk updated itself from 1.3.0 to 1.4.0`;
- after three refused checks in a row, once, with the reason;
- after two weeks without reaching GitHub, once, with the reason.

The note appears once, in the same places as the new version notice. `rtk auto-update status` shows the last check at any time.

## Undo an update

```bash
rtk auto-update rollback
```

This puts back the binary the last update replaced. The version you rolled back from is never installed again automatically; a later one is.

## Turn it off

Any one of these is enough:

```bash
rtk auto-update off                  # records your choice; nothing is installed any more
```

```bash
export RTK_NO_AUTO_UPDATE=1          # nothing is installed while this is set
```

```toml
# ~/.config/rtk/config.toml (macOS: ~/Library/Application Support/rtk/config.toml)
[update]
auto = false
```

Turning updates off while a check is running stops it before it replaces anything. If RTK cannot read `config.toml`, it neither checks nor installs until the file is fixed, since your choice may be in it.

`rtk init -g --uninstall` also turns updates off. You are still told about new versions: see [New version notice](#new-version-notice) to stop that too.

## Files

| File | Purpose |
|------|---------|
| `<data>/auto-update/state.json` | your choice, last and next check, latest release seen, versions not to reinstall |
| `<data>/auto-update/rtk.previous` | the binary the last update replaced |
| `<data>/auto-update/*.lock` | keep two rtk processes from checking or saving at the same time |

`<data>` is `~/Library/Application Support/rtk` on macOS and `~/.local/share/rtk` on Linux.
