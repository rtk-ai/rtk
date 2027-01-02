# CI/CD Flows

## PR Quality Gates (ci.yml)

Trigger: pull_request to develop or master

```
                          ┌──────────────────┐
                          │    PR opened      │
                          └────────┬─────────┘
                                   │
                          ┌────────▼─────────┐
                          │    fmt --all     │
                          └────────┬─────────┘
                                   │
                       ┌───────────▼──────────┐
                       │ clippy --all-targets │
                       └───┬───┬───┬───┬───┬──┘
                           │   │   │   │   │
           ┌───────────────┘   │   │   │   └────────────────┐
           │       ┌───────────┘   │   └───────────┐        │
           ▼       ▼              ▼               ▼        ▼
     ┌──────────┐ ┌──────────┐ ┌───────────┐ ┌─────────┐ ┌──────────┐
     │ test     │ │ security │ │ semgrep   │ │benchmark│ │ doc      │
     │ ubuntu   │ │ cargo    │ │ AST-aware │ │ no empty│ │ review   │
     │ windows  │ │ audit    │ │ diff-only │ │ or grown│ │ ai agent │
     │ macos    │ │ patterns │ │           │ │ output  │ │          │
     └────┬─────┘ └────┬─────┘ └─────┬─────┘ └────┬────┘ └────┬─────┘
          │            │             │             │            │
          └────────────┴─────────┬───┴─────────────┴────────────┘
                                 │
                      ┌──────────▼─────────┐
                      │  All must pass     │
                      │  to merge          │
                      └────────────────────┘

     + release (build, after clippy: must also pass to merge)
     + DCO check (independent, develop PRs only)
     + Dependabot (weekly: Cargo deps + GitHub Actions)
```

## Merge to develop — pre-release (cd.yml)

Trigger: push to develop | workflow_dispatch (not master) | Concurrency: cancel-in-progress

```
     ┌──────────────────┐
     │ push to develop   │
     │ OR dispatch       │
     └────────┬─────────┘
              │
     ┌────────▼──────────────────┐
     │ pre-release                │
     │ compute next version      │
     │ from conventional commits │
     │ tag = v{next}-rc.{run}    │
     └────────┬──────────────────┘
              │
     ┌────────▼──────────────────┐
     │ release.yml               │
     │ prerelease = true         │
     └────────┬──────────────────┘
              │
     ┌────────▼──────────────────┐
     │ Build                     │
     │ 5 platforms + DEB + RPM   │
     └────────┬──────────────────┘
              │
     ┌────────▼──────────────────┐
     │ GitHub Release            │
     │ (pre-release badge)       │
     │                           │
     │ Discord:  SKIPPED         │
     │ Homebrew: SKIPPED         │
     └──────────────────────────┘
```

## Merge to master — stable release (cd.yml)

Trigger: push to master (only) | Concurrency: never cancelled

```
     ┌──────────────────┐
     │ push to master    │
     └────────┬─────────┘
              │
     ┌────────▼──────────────────┐
     │ release-please            │
     │ analyze conventional      │
     │ commits                   │
     └────────┬──────────────────┘
              │
         ┌────┴────────────────┐
         │                     │
    no release           release created
         │                     │
         ▼                     ▼
  ┌──────────────┐    ┌───────────────────────┐
  │ create/update│    │ release.yml            │
  │ release PR   │    │ prerelease = false     │
  └──────────────┘    └───────────┬───────────┘
                                  │
                     ┌────────────▼────────────┐
                     │ Build                   │
                     │ 5 platforms + DEB + RPM  │
                     └────────────┬────────────┘
                                  │
                     ┌────────────▼────────────┐
                     │ GitHub Release           │
                     │ (stable, "Latest" badge) │
                     └──┬─────────┬─────────┬─────────┬──┘
                        │         │         │         │
                        ▼         ▼         ▼         ▼
                    Discord   Homebrew   latest    update feed
                    notify    tap update  tag      signed
```

## Manual release (release.yml)

Trigger: workflow_dispatch

```
     ┌────────────────────────┐
     │ workflow_dispatch       │
     │ inputs: tag, prerelease │
     └───────────┬────────────┘
                 │
     ┌───────────▼────────────┐
     │ Full build pipeline     │
     │ 5 platforms + DEB + RPM │
     └───────────┬────────────┘
                 │
          ┌──────┴──────┐
          │             │
   prerelease=false  prerelease=true
          │             │
          ▼             ▼
     Discord        pre-release
     Homebrew       badge only
     latest tag
     update feed
```

## Signed update feed (sign-update.yml)

Trigger: called by release.yml after every stable release, or the Run workflow
button of "Sign update feed"

`rtk auto-update` installs a release only through `update.json`, a feed signed
with a minisign key. The workflow lists the three newest stable releases, signs
the feed and attaches `update.json` and `update.json.minisig` to the latest
release. Nobody runs anything by hand. Until a release carries a signed feed,
installs that opted in stay on the version they have and are told why after 7
days.

The hashes it signs never come from the release page, which anyone who can edit
a release can change:

- the release just built is listed with the `checksums.txt` its own build
  produced, which `release.yml` hands to the signing job;
- an older release is listed with the hashes the last signed feed holds for it,
  once that feed's signature is checked.

A release with neither is left out. Each listed archive is then downloaded: if
the release page holds another file, the job fails and signs nothing, until the
file is put back or the release is deleted. So a signed release never changes;
publish a new version instead.

Once, to set it up:

```
minisign -G -E -W -p rtk-update.pub -s rtk-update.key
```

1. Put the public key line (the second line of `rtk-update.pub`) in the
   repository variable `RTK_UPDATE_PUBLIC_KEYS`; `release.yml` builds it into
   every binary. Several keys, separated by commas or spaces, let a backup key
   take over without breaking installed binaries. A build without the variable
   never updates itself.
2. Create the environment `update-signing`, limit its deployment branches to
   `master`, and store the whole content of `rtk-update.key` in its secret
   `RTK_UPDATE_SECRET_KEY`. Only a job of that environment, on that branch,
   can read the key. Add required reviewers to the environment to make each
   signature wait for one approval.
3. Keep a copy of the key file somewhere safe and delete the local one.

`-E` makes an Ed25519 key, the only kind rtk reads: minisign 2 makes another kind
by default. Before version 2 there is no `-E` and every key is Ed25519.

`-W` makes a key without a password, since no one is there to type it. To keep
a password, drop `-W` and store it in the environment secret
`RTK_UPDATE_KEY_PASSWORD`.

Without the variable or the secret the job prints a warning and signs nothing.
A signature that fails turns the job red without failing the release
(`update-latest-tag` in cd.yml depends on it). To sign that release, re-run the
failed job from its release run: it still has the build's checksums. The Run
workflow button of "Sign update feed" only signs again what was signed before.
The script refuses to publish a feed that no
installed rtk would accept: a legacy signature from a minisign older than 0.11,
or one that matches none of the keys in `RTK_UPDATE_PUBLIC_KEYS`.

Installs wait 7 days after a release's publication before taking it. To pull a
release within that window, delete or demote it, then press Run workflow: it
signs a feed without it, with a newer serial, on the release that is now the
latest. Installs refuse a feed older than the last one they saw, so the feed
already on the previous release is not enough.

`scripts/sign-update.sh` is what the workflow runs; `--help` shows how to run
it outside GitHub Actions.
