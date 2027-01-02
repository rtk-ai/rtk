---
title: Move to RTK Pro
description: Switch a machine from RTK to RTK Pro in two commands, what is kept, and how to go back
sidebar:
  order: 7
---

# Move to RTK Pro

RTK optimizes one developer's agent. [RTK Pro](https://pro.rtk-ai.app?utm_source=github&utm_medium=docs&utm_campaign=oss&utm_content=move-intro) is the control layer for every AI agent in your company: it stops risky commands before they run, masks secrets before the model sees them, and cuts wasted spend across every team. It is free for teams up to 20 people.

RTK Pro installs under the same `rtk` command and replaces RTK on the machine.

## 1. Create your workspace

[Start free](https://pro.rtk-ai.app/pricing?utm_source=github&utm_medium=docs&utm_campaign=oss&utm_content=move-start): sign in with Google, GitHub or Microsoft and name your team. No card needed. If your team already has a workspace, ask for its address and go to step 2.

## 2. Install and sign in

If you installed RTK with Homebrew or cargo, remove that copy first, because only one `rtk` can own the name:

```bash
brew uninstall rtk     # installed with Homebrew
cargo uninstall rtk    # installed with cargo
```

Then, on macOS, Linux or WSL:

```bash
curl -fsSL https://github.com/rtk-ai/rtk-pro-releases/releases/latest/download/install.sh | sh
rtk login --endpoint https://<your-team>.cloud.rtk-ai.app
```

`rtk` commands such as `rtk gain` ask for a licence until you sign in. `rtk login` activates it.

## What is kept

- **Your agent hooks.** They call `rtk`, which is now RTK Pro.
- **Your savings history** on this machine.

## Bring your team

Invite teammates from your workspace. Each of them runs the two commands of step 2, and gets the policies, skills and pipelines you set up.

## Go back to RTK

```bash
rtk logout
rtk uninstall
curl -fsSL https://raw.githubusercontent.com/rtk-ai/rtk/refs/heads/master/install.sh | sh
rtk init -g
```

Your savings history stays on the machine.
