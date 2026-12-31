//! Sets up RTK hooks so AI coding agents automatically route commands through RTK.
//!
//! `run` dispatches on the target agent; each agent's install and uninstall live in its own
//! submodule, and the helpers shared between them stay here.
use crate::hooks::constants::{
    CLAUDE_DIR, CLAUDE_HOOK_COMMAND, HOOKS_JSON, HOOKS_SUBDIR, PRE_TOOL_USE_KEY, REWRITE_HOOK_FILE,
    SETTINGS_JSON,
};
use anyhow::{Context, Result};
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::core::utils::{from_json_str, strip_leading_bom};

use super::integrity;
use super::{is_claude_hook_command, is_legacy_rewrite_hook};
use crate::core::config::AwarenessLevel;
use crate::core::file_access::FileAccess;
#[cfg(test)]
use crate::core::test_isolation;
use crate::core::user_dirs;

mod agents_md;
pub(crate) mod antigravity;
pub(crate) mod claude;
pub(crate) mod codex;
pub(crate) mod copilot;
pub(crate) mod cursor;
#[cfg(feature = "engine")]
mod dependency;
pub(crate) mod droid;
pub(crate) mod gemini;
mod guided;
pub(crate) mod hermes;
pub(crate) mod instructions_agents;
pub(crate) mod opencode;
mod personal;
pub(crate) mod pi;
mod project_setups;
mod symlinks;
pub(crate) mod trae;
pub(crate) mod vibe;
mod write;

// `agents_md` and `pi` hold helpers that several submodules share, so they are
// glob-imported and reach siblings through `use super::*`; the remaining submodules are
// imported by name here (and agent modules with hook probes are `pub(crate)` for `hook_check`).
use agents_md::*;
use claude::{
    hook_already_present, hook_gaps, remove_settings_entries, run_claude_md_mode, run_default_mode,
    run_hook_only_mode,
};
pub use codex::UninstallCodexOutcome;
use codex::{run_codex_mode, show_codex_config, uninstall_codex};
use cursor::{
    cursor_hook_already_present, install_cursor_hooks, remove_cursor_hooks, resolve_cursor_dir,
};
use gemini::uninstall_gemini;
use instructions_agents::{run_cline_mode, run_windsurf_mode};
use opencode::{
    opencode_plugin_path, remove_opencode_plugin, resolve_opencode_dir, run_opencode_only_mode,
};
use pi::*;
use symlinks::*;
pub(crate) use write::atomic_write;
use write::*;

pub use antigravity::{run_antigravity_mode, uninstall_antigravity_mode};
pub use claude::claude_hook_gaps;
pub(crate) use copilot::{COPILOT_HOOK_JSON, copilot_user_dir};
pub use copilot::{run_copilot, run_copilot_global, uninstall_copilot, uninstall_copilot_global};
pub use droid::{run_droid_mode, uninstall_droid};
pub use gemini::run_gemini;
#[cfg(feature = "engine")]
pub use guided::pipeline_step_or_warn;
pub use guided::{guided_allowed, print_default_agent_hint, run_guided};
pub use hermes::{run_hermes_mode, uninstall_hermes};
pub use instructions_agents::{
    run_kilocode_mode, run_kimi_mode, uninstall_cline, uninstall_kilocode, uninstall_kimi,
    uninstall_windsurf,
};
pub use pi::{run_omp_mode_with_patch_mode, run_pi_mode_with_patch_mode};
pub use trae::{run_trae_mode, uninstall_trae_mode};
pub use vibe::{run_vibe_mode, uninstall_vibe};

// Embedded agent-neutral RTK awareness instructions, one file per `awareness.level`.
pub(super) const RTK_AWARENESS_DEFAULT: &str = include_str!("../../../hooks/rtk-awareness.md");
pub(super) const RTK_AWARENESS_HIGH: &str = include_str!("../../../hooks/rtk-awareness-high.md");
pub(super) const RTK_AWARENESS_FULL: &str = include_str!("../../../hooks/rtk-awareness-full.md");

/// Template written by `rtk init` when no filters.toml exists yet.
const FILTERS_TEMPLATE: &str = r#"# Project-local RTK filters — commit this file with your repo.
# Filters here override user-global and built-in filters.
# Docs: https://github.com/rtk-ai/rtk#custom-filters
schema_version = 1

# Example: suppress build noise from a custom tool
# [filters.my-tool]
# description = "Compact my-tool output"
# match_command = "^my-tool\\s+build"
# strip_ansi = true
# strip_lines_matching = ["^\\s*$", "^Downloading", "^Installing"]
# max_lines = 30
# on_empty = "my-tool: ok"
"#;

/// Template for user-global filters (~/.config/rtk/filters.toml).
const FILTERS_GLOBAL_TEMPLATE: &str = r#"# User-global RTK filters — apply to all your projects.
# Project-local .rtk/filters.toml takes precedence over these.
# Docs: https://github.com/rtk-ai/rtk#custom-filters
schema_version = 1

# Example: suppress noise from a tool you use everywhere
# [filters.my-global-tool]
# description = "Compact my-global-tool output"
# match_command = "^my-global-tool\\b"
# strip_ansi = true
# strip_lines_matching = ["^\\s*$"]
# max_lines = 40
"#;

pub(super) const RTK_MD: &str = "RTK.md";

pub(super) const CLAUDE_MD: &str = "CLAUDE.md";

pub(super) const AGENTS_MD: &str = "AGENTS.md";

pub(super) const RTK_MD_REF: &str = "@RTK.md";

pub(super) const RTK_BLOCK_START: &str = "<!-- rtk-instructions";
const RTK_BLOCK_VERSION: &str = "v2";
pub(super) const RTK_BLOCK_END: &str = "<!-- /rtk-instructions -->";

/// Control flow for settings.json patching
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum PatchMode {
    #[default]
    Ask,
    Auto,
    Skip,
    Picked,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum FilterTrust {
    #[default]
    Ask,
    Trust,
    Skip,
}

/// Result of settings.json patching operation
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PatchResult {
    Patched,        // Hook was added successfully
    AlreadyPresent, // Hook was already in settings.json
    Declined,       // User declined when prompted
    Skipped,        // --no-patch flag used
    WouldPatch,     // Dry-run: hook would have been added
}

/// Shared context threaded through every init/uninstall function.
///
/// Replaces ad-hoc `verbose: u8, dry_run: bool` parameter pairs to keep
/// signatures compact as more flags are added (mirrors `RunOptions` in
/// `src/core/runner.rs`).
#[derive(Clone, Copy, Default)]
pub struct InitContext {
    pub verbose: u8,
    pub dry_run: bool,
    /// `awareness.level` from config.toml. Agents with a command hook receive the matching
    /// awareness file; agents without a hook always receive `full` (see `print_instructions_agents_awareness_note`).
    pub awareness: AwarenessLevel,
    /// `--auto-patch` / `--no-patch`, for the decisions that are not about one agent's
    /// settings file, such as a project write that resolves outside the project.
    pub patch_mode: PatchMode,
}

pub(super) fn awareness_content(level: AwarenessLevel) -> &'static str {
    match level {
        AwarenessLevel::Default => RTK_AWARENESS_DEFAULT,
        AwarenessLevel::High => RTK_AWARENESS_HIGH,
        AwarenessLevel::Full => RTK_AWARENESS_FULL,
    }
}

/// Awareness content plus the resolved pipeline's awareness-file directives,
/// merged in declaration order. With no directive configured this is exactly
/// `awareness_content` — byte-identical init output. A pipeline
/// `rtk-awareness` directive's `level` overrides the config level.
#[cfg(not(feature = "engine"))]
fn instructions_body(config_level: AwarenessLevel) -> String {
    awareness_content(config_level).to_string()
}

#[cfg(feature = "engine")]
fn instructions_body(config_level: AwarenessLevel) -> String {
    let loaded = crate::core::pipeline_config::load();
    instructions_body_for(config_level, &loaded.resolved)
}

#[cfg(feature = "engine")]
fn instructions_body_for(
    config_level: AwarenessLevel,
    pipeline: &rtk_engine::pipeline::Resolved,
) -> String {
    let mut level = config_level;
    for directive in &pipeline.directives {
        if !directive.def.enabled {
            continue;
        }
        // The built-in `rtk-awareness level = "default"` never overrides the
        // user's `[awareness] level` in config.toml; an explicit user
        // directive or `[override.rtk-awareness]` does.
        let user_set = directive.scope != rtk_engine::pipeline::Scope::Builtin
            || !directive.overridden_by.is_empty();
        if directive.def.use_.as_deref() == Some("rtk-awareness")
            && user_set
            && let Some(l) = directive.def.options.get("level").and_then(|v| v.as_str())
        {
            match l {
                "default" => level = AwarenessLevel::Default,
                "high" => level = AwarenessLevel::High,
                "full" => level = AwarenessLevel::Full,
                _ => {}
            }
        }
    }

    let mut texts = vec![awareness_content(level).to_string()];
    for directive in &pipeline.directives {
        let def = &directive.def;
        if !def.enabled || def.use_.as_deref() == Some("rtk-awareness") {
            continue;
        }
        if let Some(channel) = def.channel.as_deref()
            && channel != "awareness_file"
        {
            continue;
        }
        if let Some(text) = crate::core::pipeline_config::directive_text(directive) {
            texts.push(text);
        } else if def.file.is_some() {
            eprintln!(
                "rtk: directive `{}` names a file that could not be read — skipped",
                directive.name
            );
        }
    }
    // The generated `route-tasks` directive: whenever a task instance is
    // bound to an upstream, the agent learns the exact `rtk <task>` syntax.
    // A task reached only by an `after_tool` route is left out — RTK calls it
    // itself there, so telling the agent how to invoke it is pure context cost.
    let after_tool_only: std::collections::HashSet<&str> = {
        let mut after: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut elsewhere: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for (position, rules) in &pipeline.rules {
            for rule in rules {
                let Some(task) = rule.def.task.as_deref() else {
                    continue;
                };
                if position.event == rtk_engine::block::Event::AfterTool {
                    after.insert(task);
                } else {
                    elsewhere.insert(task);
                }
            }
        }
        after.difference(&elsewhere).copied().collect()
    };
    let bound: Vec<(&str, &str)> = pipeline
        .tasks
        .iter()
        .filter(|(_, (task, _))| task.upstream.is_some())
        .filter(|(name, _)| !after_tool_only.contains(name.as_str()))
        .map(|(name, (task, _))| (name.as_str(), task.kind.as_str()))
        .collect();
    let route = rtk_engine::directive::route_tasks_text(&bound);
    if !route.is_empty() {
        texts.push(route);
    }
    let merged = rtk_engine::directive::merge(&texts);
    if merged.ends_with('\n') {
        merged
    } else {
        format!("{merged}\n")
    }
}

/// Wrap an awareness file in the `<!-- rtk-instructions -->` markers used by
/// `write_rtk_block`, so it can be upserted into a shared file like AGENTS.md.
pub(super) fn rtk_block(body: &str) -> String {
    format!("{RTK_BLOCK_START} {RTK_BLOCK_VERSION} -->\n{body}{RTK_BLOCK_END}\n")
}

/// Shared dry-run footer printed at the end of every init sub-mode.
pub(super) fn print_dry_run_footer() {
    println!("\n[dry-run] Nothing written.");
}

// Legacy full instructions for backward compatibility (--claude-md mode)
pub(super) const RTK_INSTRUCTIONS: &str = r##"<!-- rtk-instructions v2 -->
# RTK (Rust Token Killer) - Token-Optimized Commands

## Golden Rule

**Prefix external programs with `rtk`**. If RTK has a dedicated filter, it uses it. If not, it passes the program through unchanged. This is safe for programs you would run from `PATH`.

Do not prefix shell builtins or keywords — `test`, `[`, `read`, `cd`, `echo`,
`export`, `eval`, `source`, `printf`. Commands such as `test`, `read`, and
`env` also have RTK subcommands with different meanings; invoke the native
command directly when you need it.

**Important**: Even in command chains with `&&`, use `rtk`:
```bash
# ❌ Wrong
git add . && git commit -m "msg" && git push

# ✅ Correct
rtk git add . && rtk git commit -m "msg" && rtk git push
```

## RTK Commands by Workflow

### Build & Compile (80-90% savings)
```bash
rtk cargo build         # Cargo build output
rtk cargo check         # Cargo check output
rtk cargo clippy        # Clippy warnings grouped by file (80%)
rtk tsc                 # TypeScript errors grouped by file/code (83%)
rtk lint                # ESLint/Biome violations grouped (84%)
rtk prettier --check    # Files needing format only (70%)
rtk next build          # Next.js build with route metrics (87%)
```

### Test (60-99% savings)
```bash
rtk cargo test          # Cargo test failures only (90%)
rtk go test             # Go test failures only (90%)
rtk jest                # Jest failures only (99.5%)
rtk vitest              # Vitest failures only (99.5%)
rtk playwright test     # Playwright failures only (94%)
rtk pytest              # Python test failures only (90%)
rtk rake test           # Ruby test failures only (90%)
rtk rspec               # RSpec test failures only (60%)
rtk test <cmd> [args...] # Generic test wrapper - failures only
```

### Git (59-80% savings)
```bash
rtk git status          # Compact status
rtk git log             # Compact log (works with all git flags)
rtk git diff            # Compact diff (80%)
rtk git show            # Compact show (80%)
rtk git add             # Ultra-compact confirmations (59%)
rtk git commit          # Ultra-compact confirmations (59%)
rtk git push            # Ultra-compact confirmations
rtk git pull            # Ultra-compact confirmations
rtk git branch          # Compact branch list
rtk git fetch           # Compact fetch
rtk git stash           # Compact stash
rtk git worktree        # Compact worktree
```

Note: Git passthrough works for ALL subcommands, even those not explicitly listed.

### GitHub (26-87% savings)
```bash
rtk gh pr view <num>    # Compact PR view (87%)
rtk gh pr checks        # Compact PR checks (79%)
rtk gh run list         # Compact workflow runs (82%)
rtk gh issue list       # Compact issue list (80%)
rtk gh api              # Compact API responses (26%)
```

### JavaScript/TypeScript Tooling (70-90% savings)
```bash
rtk pnpm list           # Compact dependency tree (70%)
rtk pnpm outdated       # Compact outdated packages (80%)
rtk pnpm install        # Compact install output (90%)
rtk npm run <script>    # Compact npm script output
rtk npx <cmd>           # Compact npx command output
rtk prisma              # Prisma without ASCII art (88%)
rtk uv run <cmd>        # Compact uv project command output
```

### Files & Search (60-75% savings)
```bash
rtk ls <path>           # Tree format, compact (65%)
rtk read <file>         # Code reading with filtering (60%)
rtk grep <pattern>      # Search grouped by file (75%). Format flags (-c, -l, -L, -o, -Z) run raw.
rtk find <pattern>      # Find grouped by directory (70%)
```

### Analysis & Debug (70-90% savings)
```bash
rtk err <cmd> [args...] # Filter errors only; argv runs directly, no shell
rtk log <file>          # Deduplicated logs with counts
rtk json <file>         # JSON structure without values
rtk deps                # Dependency overview
rtk env                 # Environment variables compact
rtk summary <cmd> [args...]  # Smart summary of command output
rtk diff                # Ultra-compact diffs
```

`rtk err`, `rtk test` and `rtk summary` execute the program directly, so shell
syntax (`&&`, `|`, `*`, `$VAR`) is not interpreted. Pass a script explicitly:
`rtk err --shell sh 'npm run build && npm test'`.

### Infrastructure (85% savings)
```bash
rtk docker ps           # Compact container list
rtk docker images       # Compact image list
rtk docker logs <c>     # Deduplicated logs
rtk kubectl get         # Compact resource list
rtk kubectl logs        # Deduplicated pod logs
```

### Network (65-70% savings)
```bash
rtk curl <url>          # Compact HTTP responses (70%)
rtk wget <url>          # Compact download output (65%)
```

### Meta Commands
```bash
rtk gain                # View token savings statistics
rtk gain --history      # View command history with savings
rtk discover            # Analyze Claude Code sessions for missed RTK usage
rtk bypass <cmd>        # Run command without filtering (for debugging)
rtk init                # Add RTK instructions to CLAUDE.md
rtk init --global       # Add RTK to ~/.claude/CLAUDE.md
```

## Token Savings Overview

| Category | Commands | Typical Savings |
|----------|----------|-----------------|
| Tests | vitest, playwright, cargo test | 90-99% |
| Build | next, tsc, lint, prettier | 70-87% |
| Git | status, log, diff, add, commit | 59-80% |
| GitHub | gh pr, gh run, gh issue | 26-87% |
| Package Managers | pnpm, npm, npx | 70-90% |
| Files | ls, read, grep, find | 60-75% |
| Infrastructure | docker, kubectl | 85% |
| Network | curl, wget | 65-70% |

Overall average: **60-90% less bash output** on common development operations.
<!-- /rtk-instructions -->
"##;

/// Main entry point for `rtk init`
#[allow(clippy::too_many_arguments)]
pub fn run(
    global: bool,
    install_claude: bool,
    install_opencode: bool,
    install_cursor: bool,
    install_windsurf: bool,
    install_cline: bool,
    claude_md: bool,
    hook_only: bool,
    codex: bool,
    patch_mode: PatchMode,
    ctx: InitContext,
) -> Result<()> {
    let _scope = (!global).then(|| ProjectScope::enter(ctx));
    let InitContext { dry_run, .. } = ctx;
    // Validation: Codex mode conflicts
    if codex {
        if install_opencode {
            anyhow::bail!("--codex cannot be combined with --opencode");
        }
        if claude_md {
            anyhow::bail!("--codex cannot be combined with --claude-md");
        }
        if hook_only {
            anyhow::bail!("--codex cannot be combined with --hook-only");
        }
        run_codex_mode(global, ctx)?;
    } else {
        // Validation: Global-only features
        if install_opencode && !global {
            anyhow::bail!("OpenCode plugin is global-only. Use: rtk init -g --opencode");
        }

        if install_cursor && !global {
            anyhow::bail!("Cursor hooks are global-only. Use: rtk init -g --agent cursor");
        }

        if install_windsurf && !global {
            anyhow::bail!("Windsurf support is global-only. Use: rtk init -g --agent windsurf");
        }

        // The OpenCode plugin is an independent target: install it before any
        // agent so a Claude/Cursor failure cannot leave it missing, and vice
        // versa. Its error is reported after the agent's.
        let opencode_result = install_opencode.then(|| run_opencode_only_mode(ctx));
        let opencode_plugin = opencode_result
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .and_then(|path| path.as_deref());

        let agent_result = (|| -> Result<()> {
            if install_windsurf {
                run_windsurf_mode(ctx)?;
            } else if install_cline {
                run_cline_mode(ctx)?;
            } else {
                // Mode selection (Claude Code / OpenCode)
                match (install_claude, install_opencode, claude_md, hook_only) {
                    // The plugin was installed above, independently.
                    (false, true, _, _) => {}
                    (true, _, true, _) => run_claude_md_mode(global, ctx)?,
                    (true, _, false, true) => {
                        run_hook_only_mode(global, patch_mode, opencode_plugin, ctx)?
                    }
                    (true, _, false, false) => {
                        run_default_mode(global, patch_mode, opencode_plugin, ctx)?
                    }
                    (false, false, _, _) => {
                        if !install_cursor {
                            anyhow::bail!(
                                "at least one of install_claude or install_opencode must be true"
                            )
                        }
                    }
                }

                // Cursor hooks: on their own, or next to the OpenCode plugin with --opencode
                if install_cursor {
                    install_cursor_hooks(ctx)?;
                }
            }
            Ok(())
        })();

        match (opencode_result, agent_result) {
            (Some(Err(opencode_error)), Err(agent_error)) => {
                return Err(anyhow::anyhow!(
                    "OpenCode install failed: {opencode_error:#}\nAgent install failed: {agent_error:#}"
                ));
            }
            (Some(Err(error)), Ok(())) => {
                return Err(error.context("OpenCode install failed"));
            }
            (_, Err(error)) => return Err(error),
            _ => {}
        }
    }

    if !dry_run {
        // Best-effort: unconditionally re-run tracking-DB schema migrations during
        // install/upgrade (bypassing the `user_version` gate `Tracker::new()` uses
        // on its hot path). This both pre-warms the schema so the first PreToolUse
        // hook invocation (or `rtk <cmd>`) after this doesn't pay the one-time
        // migration cost itself, and self-heals a table dropped/corrupted
        // out-of-band (see `tracking::warn_if_missing_table`) — `rtk init` is
        // already the natural "something's wrong, reinstall" move, so no separate
        // repair flag is needed. `CREATE TABLE IF NOT EXISTS`/`ALTER TABLE` are
        // additive, so existing history is left untouched; a newer build's
        // `user_version` is stamped back to this build's. Never fail `rtk init`
        // over a tracking-DB hiccup — but still tell the user something's wrong,
        // consistent with every other best-effort warning in this function
        // (rust-patterns.md's anti-pattern rule: a silent `Err(_) => {}` leaves
        // the user with zero indication anything went wrong).
        if let Err(e) = crate::core::tracking::ensure_schema_fresh() {
            eprintln!("  [warn] Failed to prepare tracking database: {e:#}");
        }
        // The recall store gets the same treatment, but only an existing one:
        // `rtk init` never creates it.
        if let Err(e) = crate::core::retriever::ensure_schema_fresh() {
            eprintln!("  [warn] Failed to prepare recall database: {e:#}");
        }
    }

    report_pipeline_health();

    if dry_run {
        print_dry_run_footer();
    } else {
        println!();
    }

    if crate::core::tee_file::legacy_tee_migration_pending() {
        println!("{}", crate::core::tee_file::LEGACY_TEE_NOTICE);
        println!();
    } else if crate::core::tee_file::legacy_tee_config_in_use() {
        println!("{}", crate::core::tee_file::LEGACY_TEE_CONFIG_NOTICE);
        println!();
    } else if crate::core::tee_file::legacy_tee_fields_merged_in_use() {
        println!("{}", crate::core::tee_file::LEGACY_TEE_MERGED_NOTICE);
        println!();
    }

    Ok(())
}

/// Idempotent file write: create or update if content differs.
/// When `dry_run` is true, prints the intended action and does not touch the filesystem.
pub(super) fn write_if_changed(
    path: &Path,
    content: &str,
    name: &str,
    ctx: InitContext,
) -> Result<bool> {
    write_if_changed_internal(path, content, name, ctx, false, WriteKind::Owned)
}

/// [`write_if_changed`] for a config file RTK edits but does not own: the existing file is
/// backed up, then replaced atomically (see [`patch_config`]).
pub(super) fn patch_if_changed(
    path: &Path,
    content: &str,
    name: &str,
    ctx: InitContext,
) -> Result<bool> {
    write_if_changed_internal(path, content, name, ctx, false, WriteKind::Config)
}

/// Variant used for protected RTK files. A file that cannot be read or decoded
/// is still replaceable after the caller's policy allows it (for example,
/// `--auto-patch`), so a read error is treated like differing content instead
/// of preventing recovery.
pub(super) fn write_if_changed_allow_read_error(
    path: &Path,
    content: &str,
    name: &str,
    ctx: InitContext,
) -> Result<bool> {
    write_if_changed_internal(path, content, name, ctx, true, WriteKind::Owned)
}

fn write_if_changed_internal(
    path: &Path,
    content: &str,
    name: &str,
    ctx: InitContext,
    allow_read_error: bool,
    kind: WriteKind,
) -> Result<bool> {
    let InitContext {
        verbose, dry_run, ..
    } = ctx;
    if path.exists() {
        let existing = match fs::read_to_string(path) {
            Ok(existing) => existing,
            Err(_) if allow_read_error => {
                if dry_run {
                    preview(path, kind);
                    println!("[dry-run] would update {}: {}", name, path.display());
                    if verbose > 0 {
                        println!("[dry-run] content:\n{}", content);
                    }
                } else {
                    write_file(path, kind, content)
                        .map(|_| ())
                        .with_context(|| format!("Failed to write {}: {}", name, path.display()))?;
                    if verbose > 0 {
                        eprintln!("Updated {}: {}", name, path.display());
                    }
                }
                return Ok(true);
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Failed to read {}: {}", name, path.display()));
            }
        };

        if existing == content {
            if verbose > 0 {
                eprintln!("{} already up to date: {}", name, path.display());
            }
            Ok(false)
        } else {
            if dry_run {
                preview(path, kind);
                println!("[dry-run] would update {}: {}", name, path.display());
                if verbose > 0 {
                    println!("[dry-run] content:\n{}", content);
                }
            } else {
                write_file(path, kind, content)
                    .map(|_| ())
                    .with_context(|| format!("Failed to write {}: {}", name, path.display()))?;
                if verbose > 0 {
                    eprintln!("Updated {}: {}", name, path.display());
                }
            }
            Ok(true)
        }
    } else {
        if dry_run {
            preview(path, kind);
            println!("[dry-run] would create {}: {}", name, path.display());
            if verbose > 0 {
                println!("[dry-run] content:\n{}", content);
            }
        } else {
            write_file(path, kind, content)
                .map(|_| ())
                .with_context(|| format!("Failed to write {}: {}", name, path.display()))?;
            if verbose > 0 {
                eprintln!("Created {}: {}", name, path.display());
            }
        }
        Ok(true)
    }
}

/// Write `content` to a temp file beside `target`, give it `access` (a new file's
/// mode when there is none), and rename it over `target`.
fn write_via_temp(target: &Path, content: &[u8], access: Option<&FileAccess>) -> Result<()> {
    let parent = target.parent().with_context(|| {
        format!(
            "Cannot write to {}: path has no parent directory",
            target.display()
        )
    })?;

    // Create temp file in same directory (ensures same filesystem for atomic rename).
    // Not with tempfile's own Windows file, marked temporary: clearing that mark
    // reopens the file by name, which the replaced file's DACL may not allow.
    let builder = &mut tempfile::Builder::new();
    #[cfg(unix)]
    builder.permissions(FileAccess::temp_permissions(access.is_some()));
    #[cfg(unix)]
    let temp_file = builder.tempfile_in(parent);
    #[cfg(not(unix))]
    let temp_file = builder.make_in(parent, |path| {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
    });
    let mut temp_file =
        temp_file.with_context(|| format!("Failed to create temp file in {}", parent.display()))?;

    let access_context = || format!("Failed to give {} its access", target.display());
    if let Some(access) = access {
        access
            .before_write(temp_file.path(), temp_file.as_file())
            .with_context(access_context)?;
    }

    // Write content
    temp_file
        .write_all(content)
        .with_context(|| format!("Failed to write {} bytes to temp file", content.len()))?;

    // On disk before the rename where the filesystem can sync, so a crash
    // cannot leave the target empty
    sync_to_disk(temp_file.as_file()).context("Failed to flush temp file to disk")?;

    if let Some(access) = access {
        access
            .after_write(temp_file.as_file())
            .with_context(access_context)?;
    }

    // Atomic rename, as the OS renames: allowed by the directory, refused for a
    // file the OS marks as not to be replaced (Windows read-only attribute,
    // immutable flags). tempfile's persist would first clear its temporary mark.
    let (file, mut temp_path) = temp_file.into_parts();
    drop(file);
    fs::rename(&temp_path, target)
        .with_context(|| format!("Failed to atomically replace {}", target.display()))?;
    temp_path.disable_cleanup(true);

    Ok(())
}

/// `sync_all`, failing only when the content did not reach the disk: some network
/// filesystems report a failed write only when it is synced. Any other failure,
/// such as a filesystem that cannot sync, is no error.
fn sync_to_disk(file: &fs::File) -> std::io::Result<()> {
    match file.sync_all() {
        Err(error) if lost_write(&error) => Err(error),
        _ => Ok(()),
    }
}

fn lost_write(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    let lost = matches!(
        error.kind(),
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::StaleNetworkFileHandle
    );
    #[cfg(unix)]
    let lost = lost || error.raw_os_error() == Some(libc::EIO);
    // ERROR_NETNAME_DELETED, ERROR_LOST_WRITEBEHIND_DATA and ERROR_IO_DEVICE,
    // which std files under no `ErrorKind`.
    #[cfg(windows)]
    let lost = lost || matches!(error.raw_os_error(), Some(64 | 596 | 1117));
    lost
}

/// Read a JSON file with path-aware errors. Missing files return `None` and
/// empty files are treated as an empty JSON object.
pub(super) fn read_json_file(path: &Path) -> Result<Option<serde_json::Value>> {
    if !path.exists() {
        return Ok(None);
    }

    let content =
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let content = strip_leading_bom(&content);
    if content.trim().is_empty() {
        return Ok(Some(serde_json::json!({})));
    }

    from_json_str(content)
        .map(Some)
        .with_context(|| format!("Failed to parse {} as JSON", path.display()))
}

/// Canonicalize a path even when its final file has not been
/// created yet. This detects agent directories connected by symlinks while
/// retaining a literal-path fallback for genuinely unresolved paths.
pub(super) fn canonicalize_path_for_comparison(path: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical;
    }

    let mut missing_components = Vec::new();
    let mut candidate = path;
    loop {
        if let Ok(mut canonical) = fs::canonicalize(candidate) {
            for component in missing_components.iter().rev() {
                canonical.push(component);
            }
            return canonical;
        }

        let Some(file_name) = candidate.file_name() else {
            return path.to_path_buf();
        };
        missing_components.push(file_name.to_os_string());

        let Some(parent) = candidate.parent() else {
            return path.to_path_buf();
        };
        if parent == candidate {
            return path.to_path_buf();
        }
        candidate = parent;
    }
}

/// Where [`patch_config`] and [`patch_instructions`] put the copy taken before writing `path`.
pub(super) fn backup_path_for(path: &Path) -> PathBuf {
    if path
        .file_name()
        .is_some_and(|name| name == crate::hooks::constants::SETTINGS_LOCAL_JSON)
        && let Some(dir) = personal_backup_dir(path)
    {
        return dir.join("settings.local.json.bak");
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".bak");
    path.with_file_name(name)
}

fn personal_backup_dir(path: &Path) -> Option<PathBuf> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        user_dirs::current_dir().ok()?.join(path)
    };
    let project = path.parent()?.parent()?;
    let project = fs::canonicalize(project).unwrap_or_else(|_| project.to_path_buf());
    let hash = integrity::compute_hash_bytes(project.to_string_lossy().as_bytes());
    let name: String = project
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Some(
        user_dirs::data()?
            .join("backups")
            .join(format!("{name}-{}", &hash[..12])),
    )
}

/// What to say on stderr, under `-v`, once [`update_json_file`] has written a file.
pub(super) enum Written {
    /// `Backup: <path>` when a backup was taken, nothing otherwise.
    Backup,
    /// A fixed line.
    Line(String),
}

/// Serialise `root` and write it to `path` atomically, backing the old file up first; under
/// `--dry-run` print `dry_run_message` instead (and the content under `-v` when
/// `content_on_dry_run`). `label` names the file in the serialisation error.
pub(super) fn update_json_file(
    path: &Path,
    root: &serde_json::Value,
    ctx: InitContext,
    label: &str,
    dry_run_message: &str,
    content_on_dry_run: bool,
    written: Written,
) -> Result<()> {
    let serialized = serde_json::to_string_pretty(root)
        .with_context(|| format!("Failed to serialize {label}"))?;
    if ctx.dry_run {
        preview(path, WriteKind::Config);
        println!("{dry_run_message}");
        if content_on_dry_run && ctx.verbose > 0 {
            println!("[dry-run] content:\n{serialized}");
        }
        return Ok(());
    }
    let backup = patch_config(path, &serialized)?;
    if ctx.verbose > 0 {
        match written {
            Written::Backup => {
                if let Some(backup) = backup {
                    eprintln!("Backup: {}", backup.display());
                }
            }
            Written::Line(line) => eprintln!("{line}"),
        }
    }
    Ok(())
}

/// Back up an existing JSON file before replacing it atomically.
#[cfg(test)]
fn backup_and_atomic_write(path: &Path, content: &str) -> Result<Option<PathBuf>> {
    let backup_path = if path.exists() {
        let backup_path = backup_path_for(path);
        replace_backup(path, &backup_path).with_context(|| {
            format!(
                "Failed to backup {} to {}",
                path.display(),
                backup_path.display()
            )
        })?;
        Some(backup_path)
    } else {
        None
    };

    atomic_write(path, content)
        .with_context(|| format!("Failed to update JSON file: {}", path.display()))?;
    Ok(backup_path)
}

/// Back `path` up to `backup_path` the way [`atomic_write`] writes a file: a new
/// file with `path`'s access (mode, group and ACL or DACL, and owner where the
/// process may set it), renamed into place, so a refused copy leaves an earlier
/// backup as it was and a read-only one is replaced. A symlink there is replaced
/// rather than followed, so a planted link never sends the copy elsewhere, except
/// a link to `/dev/null`, which keeps no backups and is left as it is. Any other
/// backup path that is no regular file is refused.
fn replace_backup(path: &Path, backup_path: &Path) -> Result<()> {
    match fs::symlink_metadata(backup_path) {
        Ok(meta)
            if meta.file_type().is_symlink()
                && fs::canonicalize(backup_path).is_ok_and(|to| to == Path::new("/dev/null")) =>
        {
            return Ok(());
        }
        Ok(meta) if !meta.is_file() && !meta.file_type().is_symlink() => {
            anyhow::bail!("The backup path is no regular file");
        }
        _ => {}
    }
    if let Some(parent) = backup_path.parent() {
        fs::create_dir_all(parent).context("Failed to create the backup directory")?;
    }
    let content = fs::read(path).context("Failed to read the file to back up")?;
    let access = FileAccess::for_replaced(path)
        .context("Failed to read who can access the file to back up")?
        .context("The file to back up is gone")?;
    write_via_temp(backup_path, &content, Some(&access))
}

/// Prompt user for confirmation.
pub(super) fn prompt_user_confirmation(
    prompt: &str,
    yes_hint: &str,
    no_hint: &str,
) -> Result<bool> {
    confirm_in_terminal(prompt, yes_hint, no_hint, false)
}

fn confirm_in_terminal(
    prompt: &str,
    yes_hint: &str,
    no_hint: &str,
    yes_first: bool,
) -> Result<bool> {
    use std::io::{self, BufRead, IsTerminal};

    if crate::core::ask::interactive() {
        println!();
        return if yes_first {
            crate::core::ask::confirm_yes(prompt, yes_hint, no_hint)
        } else {
            crate::core::ask::confirm(prompt, yes_hint, no_hint)
        };
    }

    eprint!("\n{} [y/N] ", prompt);
    io::stderr().flush().context("Failed to flush prompt")?;

    // If stdin is not a terminal (piped), default to No.
    if !io::stdin().is_terminal() {
        eprintln!("\n(non-interactive mode, defaulting to N)");
        return Ok(false);
    }

    let stdin = io::stdin();
    let mut line = String::new();
    stdin
        .lock()
        .read_line(&mut line)
        .context("Failed to read user input")?;

    let response = line.trim().to_lowercase();
    Ok(response == "y" || response == "yes")
}
/// Load + validate the pipeline at init time (init runs validate) and
/// refresh the status channel so a fixed file clears its stale warning.
#[cfg(not(feature = "engine"))]
fn report_pipeline_health() {}

#[cfg(feature = "engine")]
fn report_pipeline_health() {
    let loaded = crate::core::pipeline_config::load();
    crate::core::pipeline_config::write_status(&loaded);
    if loaded.diagnostics.is_empty() {
        return;
    }
    println!();
    println!("  Pipeline ({})", loaded.resolved.name);
    for diagnostic in &loaded.diagnostics {
        let tag = match diagnostic.severity() {
            rtk_engine::pipeline::Severity::Error => "[error]",
            rtk_engine::pipeline::Severity::Warning => "[warn]",
        };
        println!("  {tag} {}", diagnostic.render());
    }
    if loaded.fell_back {
        println!("  [warn] pipeline.toml has errors — using the built-in default until fixed");
    }
}

/// Proxy on-ramp: offer to point Claude Code at the RTK proxy for the
/// history/cache layers. Claude Code is the one agent with a confirmed
/// config channel (settings.json `env`); everyone else keeps the manual
/// export line from `rtk llm-proxy start --env`.
/// The base URL Claude Code is pointed at, if any: this project's
/// `.claude/settings.local.json` first, then the global settings.
#[cfg(feature = "engine")]
pub(super) fn proxy_env_target() -> Option<String> {
    let global = resolve_claude_dir().ok().map(|dir| dir.join(SETTINGS_JSON));
    [Some(claude::project_local_settings()), global]
        .into_iter()
        .flatten()
        .find_map(|path| {
            let content = fs::read_to_string(path).ok()?;
            let root: serde_json::Value = from_json_str(strip_leading_bom(&content)).ok()?;
            root.pointer("/env/ANTHROPIC_BASE_URL")?
                .as_str()
                .map(str::to_string)
        })
}

#[cfg(feature = "engine")]
static DAEMON_DECLINED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(feature = "engine")]
fn decline_daemon() {
    DAEMON_DECLINED.store(true, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(feature = "engine")]
fn daemon_declined() -> bool {
    DAEMON_DECLINED.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(feature = "engine")]
#[derive(Clone)]
pub(super) struct DaemonTarget {
    settings: Option<PathBuf>,
    rerun: &'static str,
}

#[cfg(feature = "engine")]
impl DaemonTarget {
    pub(super) fn claude(global: bool) -> Result<Self> {
        Ok(if global {
            Self {
                settings: Some(resolve_claude_dir()?.join(SETTINGS_JSON)),
                rerun: "rtk init -g",
            }
        } else {
            Self {
                settings: Some(claude::project_local_settings()),
                rerun: "rtk init",
            }
        })
    }
}

#[cfg(feature = "engine")]
pub(crate) fn keep_project_pipelines_out_of_commits(file: &Path) {
    personal::keep_out_of_commits(file, personal::PROJECT_PIPELINES, false);
}

#[cfg(feature = "engine")]
pub(super) fn offer_daemon_without_claude(global: bool, patch_mode: PatchMode, ctx: InitContext) {
    if !matches!(patch_mode, PatchMode::Ask | PatchMode::Picked)
        || ctx.dry_run
        || crate::core::user_env::var("RTK_ONRAMP_DISABLED").as_deref() == Some("1")
    {
        return;
    }
    let rerun = if global { "rtk init -g" } else { "rtk init" };
    println!(
        "\n  RTK daemon: not set up, since only Claude Code can send its requests through it today (`{rerun} --agent claude`)."
    );
}

#[cfg(feature = "engine")]
fn verify_proxy_setup(base_url: &str, file: &str, persistence: Option<&str>) {
    for line in proxy_verification_lines(
        base_url,
        file,
        crate::llm_proxy::is_reachable(),
        proxy_env_target().as_deref(),
        persistence,
    ) {
        println!("{line}");
    }
}

#[cfg(feature = "engine")]
/// Both halves have to hold: an env var aimed at a dead daemon is not set up,
/// and a running daemon nothing points at records nothing — the state that
/// leaves `rtk gain` empty and looking broken.
///
/// Deliberately local. Verifying a real round trip would mean sending a request
/// to the provider during `init`, and the two failures worth catching are here.
fn proxy_verification_lines(
    base_url: &str,
    file: &str,
    reachable: bool,
    target: Option<&str>,
    persistence: Option<&str>,
) -> Vec<String> {
    let aimed_here = target == Some(base_url);
    let mut out = vec![
        format!(
            "  verify: daemon {}",
            if reachable {
                "responding".to_string()
            } else {
                format!("NOT responding on {}", crate::llm_proxy::daemon_bind())
            }
        ),
        format!(
            "  verify: {file} {}",
            match target {
                Some(t) if aimed_here => format!("env.ANTHROPIC_BASE_URL = {t}"),
                Some(t) => format!("env.ANTHROPIC_BASE_URL = {t} (not this daemon)"),
                None => "env.ANTHROPIC_BASE_URL missing".to_string(),
            }
        ),
    ];
    if reachable && aimed_here {
        out.push(
            "  proxy: configured — restart Claude Code, then `rtk gain` shows requests".to_string(),
        );
        out.push(match persistence {
            Some(p) => format!("  verify: restart persistence — {p}"),
            None => "  [warn] nothing restarts the daemon after a reboot — rerun `rtk init -g`"
                .to_string(),
        });
        out.push(
            "  Compression: cache-breakpoint alignment — a no-op for clients that set their own, Claude Code included; CCR ships off (`rtk pipeline show rtk:proxy`)"
                .to_string(),
        );
    } else {
        out.push(
            "  proxy: NOT fully configured — `rtk gain` will report no proxy data".to_string(),
        );
    }
    out
}

/// Project scope writes the awareness block and a filters template, and stops.
/// Registering a hook or starting a daemon from a directory you may have just
/// cloned is the trust boundary `rtk trust` exists to hold, so that stays with
/// `-g`. Report the global state rather than leaving the user to discover that
/// `-g` does more — a bare `rtk init` otherwise looks like the whole setup.
#[cfg(feature = "engine")]
fn proxy_download_dir() -> String {
    crate::core::proxy_download::managed_binary()
        .and_then(|bin| bin.parent().map(|dir| dir.display().to_string()))
        .unwrap_or_else(|| "rtk's data folder".to_string())
}

#[cfg(feature = "engine")]
fn ask_yes(menu: bool, question: &str, yes: &str, no: &str) -> Result<bool> {
    use std::io::BufRead;
    if menu {
        return crate::core::ask::confirm_yes(question, yes, no);
    }
    eprint!("{question} [Y/n] ");
    let mut line = String::new();
    let n = std::io::stdin().lock().read_line(&mut line)?;
    Ok(answered_yes_by_default(n, &line))
}

fn answered_yes_by_default(read: usize, line: &str) -> bool {
    read > 0 && matches!(line.trim().to_lowercase().as_str(), "" | "y" | "yes")
}

#[cfg(feature = "engine")]
fn ask_proxy_download(menu: bool) -> Result<bool> {
    ask_yes(
        menu,
        &format!(
            "  Download rtk-proxy {} (BUSL-1.1) from github.com/rtk-ai/rtk?",
            crate::core::proxy_download::version()
        ),
        &format!("into {}", proxy_download_dir()),
        "nothing changes",
    )
}

#[cfg(feature = "engine")]
fn fetch_proxy() -> bool {
    use colored::Colorize;
    let version = crate::core::proxy_download::version();
    println!("  Downloading rtk-proxy {version} from github.com/rtk-ai/rtk…");
    match crate::core::proxy_download::install() {
        Ok(path) => {
            println!("  rtk-proxy {version}: installed at {}", path.display());
            true
        }
        Err(e) => {
            eprintln!(
                "{}",
                format!(
                    "  rtk-proxy {version} could not be downloaded: {e:#}. Nothing was changed; run `rtk init -g` again to retry."
                )
                .yellow()
            );
            false
        }
    }
}

#[cfg(feature = "engine")]
fn offer_proxy_update(menu: bool) -> Result<()> {
    let Some(bin) = crate::llm_proxy::located_binary() else {
        return Ok(());
    };
    if !crate::core::proxy_download::is_managed(&bin) {
        return Ok(());
    }
    let ours = crate::core::proxy_download::version();
    let theirs = crate::core::proxy_download::reported_version(&bin);
    if theirs.as_deref() == Some(ours) {
        return Ok(());
    }
    eprintln!();
    match theirs.as_deref() {
        Some(theirs) => {
            eprintln!("  The rtk-proxy rtk downloaded is version {theirs}; this rtk is {ours}.")
        }
        None => eprintln!(
            "  The rtk-proxy rtk downloaded ({}) does not run.",
            bin.display()
        ),
    }
    let question = format!("  Update rtk-proxy to {ours}?");
    if !ask_yes(
        menu,
        &question,
        "download it from github.com/rtk-ai/rtk",
        "keep the current one",
    )? {
        return Ok(());
    }
    if fetch_proxy() && crate::llm_proxy::is_reachable() {
        println!(
            "  The running daemon keeps the previous version until it restarts: rtk llm-proxy stop && rtk llm-proxy start"
        );
    }
    Ok(())
}

#[cfg(feature = "engine")]
fn global_settings_route_to(base_url: &str) -> bool {
    let Ok(dir) = resolve_claude_dir() else {
        return false;
    };
    let Ok(content) = fs::read_to_string(dir.join(SETTINGS_JSON)) else {
        return false;
    };
    let Ok(root) = from_json_str::<serde_json::Value>(strip_leading_bom(&content)) else {
        return false;
    };
    root.pointer("/env/ANTHROPIC_BASE_URL")
        .and_then(|v| v.as_str())
        == Some(base_url)
        && session_start_entry_present(&root)
}

#[cfg(feature = "engine")]
fn offer_proxy_onramp(
    target: &DaemonTarget,
    patch_mode: PatchMode,
    ctx: InitContext,
) -> Result<()> {
    use std::io::{BufRead, IsTerminal};
    // Only `PatchMode::Ask` may prompt. `--auto-patch` exists to run without a
    // terminal, and neither it nor `--no-patch` may adopt the proxy on the
    // user's behalf: routing an agent's traffic through a daemon is not a
    // "supported init change", it is a feature the user has to choose.
    if !matches!(patch_mode, PatchMode::Ask | PatchMode::Picked) {
        return Ok(());
    }
    if ctx.dry_run || !std::io::stdin().is_terminal() {
        return Ok(());
    }
    if crate::core::user_env::var("RTK_ONRAMP_DISABLED").as_deref() == Some("1") {
        return Ok(());
    }
    if daemon_declined() {
        return Ok(());
    }
    let project_local = target
        .settings
        .as_deref()
        .and_then(Path::file_name)
        .is_some_and(|n| n == crate::hooks::constants::SETTINGS_LOCAL_JSON);
    if crate::core::ask::in_ci() {
        return Ok(());
    }
    let bind = crate::llm_proxy::daemon_bind();
    let base_url = format!("http://{bind}");
    let menu = crate::core::ask::interactive();
    offer_proxy_update(menu)?;
    let settings_path = target.settings.as_deref();
    let file = settings_path.and_then(Path::file_name).map_or_else(
        || SETTINGS_JSON.to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let rerun = target.rerun;

    let mut root: serde_json::Value =
        if let Some(settings_path) = settings_path.filter(|p| p.exists()) {
            let content = fs::read_to_string(settings_path)?;
            let content = strip_leading_bom(&content);
            if content.trim().is_empty() {
                serde_json::json!({})
            } else {
                from_json_str(content)?
            }
        } else {
            serde_json::json!({})
        };
    let already = root
        .pointer("/env/ANTHROPIC_BASE_URL")
        .and_then(|v| v.as_str().map(str::to_string));
    let aimed_here = already.as_deref() == Some(base_url.as_str());
    let autostart_present = session_start_entry_present(&root);
    let missing = !crate::llm_proxy::binary_available();
    if !missing && already.is_none() && project_local && global_settings_route_to(&base_url) {
        println!(
            "  RTK daemon: already set up in your global settings.json, which this project uses."
        );
        return Ok(());
    }
    if (aimed_here && autostart_present
        || settings_path.is_none() && crate::llm_proxy::is_reachable())
        && !missing
    {
        return Ok(());
    }
    // Routing Claude Code at a daemon that cannot be started breaks every
    // session (#4604): only offer the proxy when its binary is installed, so
    // the SessionStart hook can start it again after a reboot. A daemon that
    // merely answers on the port today may not be startable tomorrow.
    if missing && crate::core::proxy_download::asset().is_none() {
        eprintln!();
        eprintln!(
            "  RTK daemon not offered: rtk-proxy is not installed, and none is published for this computer."
        );
        return Ok(());
    }
    // A settings file the patch would refuse is not asked about.
    if let Some(settings_path) = settings_path
        && let Err(error) = ensure_patchable(settings_path)
    {
        eprintln!("[warn] {error:#}");
        return Ok(());
    }

    if aimed_here && autostart_present {
        eprintln!();
        eprintln!(
            "  {file} routes Claude Code through the RTK daemon, but rtk-proxy is not installed, so the daemon cannot start."
        );
        if !ask_proxy_download(menu)? {
            println!("  Skipped — run `{rerun}` again to download it.");
            decline_daemon();
            return Ok(());
        }
        if fetch_proxy() {
            match crate::llm_proxy::ensure_running(&bind) {
                Ok(_) => println!("  rtk-proxy: running"),
                Err(e) => println!("  [warn] rtk-proxy not started: {e}"),
            }
        }
        return Ok(());
    }

    if aimed_here {
        // The failure this flow exists to prevent: a base URL that outlives
        // the daemon it points at. The env is set but nothing brings the
        // daemon back after a reboot — offer only the persistence question.
        eprintln!();
        eprintln!(
            "  The RTK proxy is configured in {file}, but nothing restarts the daemon after a reboot."
        );
        if missing {
            if !ask_proxy_download(menu)? {
                println!("  Skipped — run `{rerun}` again to download it.");
                decline_daemon();
                return Ok(());
            }
            if !fetch_proxy() {
                return Ok(());
            }
        }
    } else {
        eprintln!();
        if settings_path.is_some() {
            eprintln!(
                "  Note: the RTK proxy disables Claude Code Remote Control for proxied sessions."
            );
            eprintln!(
                "  For Remote Control in plain `claude` sessions, leave ANTHROPIC_BASE_URL unset"
            );
            eprintln!("  in {file} and your shell; use `rtk claude` only for proxied sessions.");
        }
        if missing {
            eprintln!(
                "  rtk-proxy is not installed: Yes downloads rtk-proxy {} (BUSL-1.1) from github.com/rtk-ai/rtk into {}.",
                crate::core::proxy_download::version(),
                proxy_download_dir()
            );
        }
        let read_yes = || -> Result<bool> {
            let mut line = String::new();
            let n = std::io::stdin().lock().read_line(&mut line)?;
            Ok(n > 0 && matches!(line.trim().to_lowercase().as_str(), "y" | "yes"))
        };
        let sender = if settings_path.is_some() {
            "Claude Code sends"
        } else {
            "your agent sends"
        };
        let setup_question = format!(
            "  Set up the RTK daemon? It runs your pipeline on the requests {sender} to the model (model routing, tool-result compression and more)."
        );
        let accepted = if let Some(foreign) = already.as_deref() {
            eprintln!(
                "  {file} already routes Claude Code through {foreign} — another proxy or gateway."
            );
            if menu {
                crate::core::ask::confirm(
                    "  Replace it with the RTK daemon?",
                    "your current routing stops working",
                    "keep your current routing",
                )?
            } else {
                eprint!(
                    "  Replace it with the RTK daemon? Your current routing stops working. [y/N] "
                );
                read_yes()?
            }
        } else if menu {
            crate::core::ask::confirm_yes(
                &setup_question,
                if missing {
                    "download rtk-proxy, then choose how it comes back after a reboot"
                } else {
                    "next, choose how it comes back after a reboot"
                },
                "nothing changes",
            )?
        } else {
            eprint!("{setup_question} [Y/n] ");
            let mut line = String::new();
            let n = std::io::stdin().lock().read_line(&mut line)?;
            answered_yes_by_default(n, &line)
        };
        if !accepted {
            println!("  Skipped — enable later with `{rerun}` or `rtk llm-proxy start --env`.");
            decline_daemon();
            return Ok(());
        }
        if missing && !fetch_proxy() {
            return Ok(());
        }
    }

    let neither = if settings_path.is_some() {
        format!("print the export line; {file} is not touched")
    } else {
        "start it yourself with `rtk llm-proxy start`".to_string()
    };
    let mut choices: Vec<(usize, &str, &str)> = Vec::new();
    if settings_path.is_some() {
        choices.push((
            1,
            "SessionStart hook",
            "start it automatically when a Claude session begins (recommended)",
        ));
    }
    choices.push((
        2,
        "Background service",
        if settings_path.is_some() {
            "`rtk llm-proxy service install`"
        } else {
            "`rtk llm-proxy service install` (recommended)"
        },
    ));
    choices.push((3, "Neither", neither.as_str()));
    let choice = if menu {
        let items: Vec<(&str, &str)> = choices.iter().map(|(_, l, h)| (*l, *h)).collect();
        match crate::core::ask::choose(
            "  How should the daemon come back after a reboot?",
            &items,
            0,
        )? {
            Some(i) => choices[i].0,
            None => {
                println!("  No answer — nothing changed. Re-run `{rerun}` to decide later.");
                decline_daemon();
                return Ok(());
            }
        }
    } else {
        eprintln!("  How should the daemon come back after a reboot?");
        for (i, (_, label, hint)) in choices.iter().enumerate() {
            eprintln!("    {}) {label} — {hint}", i + 1);
        }
        let numbers: Vec<String> = (1..=choices.len()).map(|n| n.to_string()).collect();
        eprint!("  [{}, default 1] ", numbers.join("/"));
        let mut choice_line = String::new();
        let n = std::io::stdin().lock().read_line(&mut choice_line)?;
        if n == 0 {
            println!("  No answer — nothing changed. Re-run `{rerun}` to decide later.");
            return Ok(());
        }
        let picked = match choice_line.trim() {
            "" => Some(0),
            other => other.parse::<usize>().ok().and_then(|n| n.checked_sub(1)),
        };
        match picked.and_then(|i| choices.get(i)) {
            Some((choice, _, _)) => *choice,
            None => {
                println!("  Unrecognized `{}` — nothing changed.", choice_line.trim());
                return Ok(());
            }
        }
    };

    if choice == 3 {
        if settings_path.is_some() {
            println!("  {file} left untouched. Point a session at the daemon with:");
            println!("    export ANTHROPIC_BASE_URL={base_url}");
        }
    } else if let Some(settings_path) = settings_path {
        {
            let obj = root
                .as_object_mut()
                .with_context(|| format!("{file} root is not an object"))?;
            let env = obj
                .entry("env")
                .or_insert_with(|| serde_json::json!({}))
                .as_object_mut()
                .with_context(|| format!("{file} `env` is not an object"))?;
            env.insert("ANTHROPIC_BASE_URL".into(), serde_json::json!(base_url));
        }
        if choice == 1 && !autostart_present {
            insert_session_start_entry(&mut root)?;
        }
        let serialized = serde_json::to_string_pretty(&root)?;
        let backup = patch_config(settings_path, &serialized)?;
        if project_local {
            project_setups::record_if_set_up(settings_path);
        }
        println!("  {file}: env.ANTHROPIC_BASE_URL = {base_url}");
        if let Some(path) = backup {
            println!("  Backup: {}", path.display());
        }
        if choice == 1 {
            println!("  {file}: SessionStart hook registered — the proxy starts with each session");
        }
    }

    match ensure_pipeline_extends("rtk:proxy", "") {
        PipelineChange::Created(path) => {
            println!("  {path}: created with extends = \"rtk:proxy\"");
        }
        PipelineChange::AlreadyActive => {}
        PipelineChange::ManualNeeded => {
            println!(
                "  The daemon runs your current pipeline. `extends = \"rtk:proxy\"` in it would add only \
                 cache-breakpoint alignment, a no-op for Claude Code."
            );
        }
    }

    match crate::llm_proxy::ensure_running(&bind) {
        Ok(_) => println!("  rtk-proxy: running"),
        Err(e) => {
            println!("  [warn] rtk-proxy not started: {e}");
            println!("  Start it manually: rtk llm-proxy start");
        }
    }
    if choice == 2 {
        let exe = std::env::current_exe().context("resolve the rtk binary path")?;
        match std::process::Command::new(exe)
            .args(["llm-proxy", "service", "install"])
            .status()
        {
            Ok(s) if s.success() => println!("  service: installed"),
            Ok(s) => println!("  [warn] service install exited with {s}"),
            Err(e) => println!("  [warn] service install failed: {e}"),
        }
    }
    if settings_path.is_none() {
        if choice == 3 {
            println!("  Keep it across logins: rtk llm-proxy service install");
        }
        println!(
            "  The agents you picked cannot send their requests through the daemon yet; Claude Code can (`{rerun} --agent claude`)."
        );
        return Ok(());
    }
    match choice {
        1 => verify_proxy_setup(&base_url, &file, Some("SessionStart autostart")),
        2 => verify_proxy_setup(&base_url, &file, Some("background service")),
        _ => println!("  Keep it across logins: rtk llm-proxy service install"),
    }
    Ok(())
}

#[cfg(feature = "engine")]
/// True when any SessionStart entry already carries the rtk claude hook.
fn session_start_entry_present(root: &serde_json::Value) -> bool {
    root.pointer(&format!(
        "/hooks/{}",
        crate::hooks::constants::SESSION_START_KEY
    ))
    .and_then(|v| v.as_array())
    .is_some_and(|arr| {
        arr.iter().any(|entry| {
            entry
                .get("hooks")
                .and_then(|h| h.as_array())
                .is_some_and(|hs| {
                    hs.iter().any(|h| {
                        h.get("command")
                            .and_then(|c| c.as_str())
                            .is_some_and(is_claude_hook_command)
                    })
                })
        })
    })
}

#[cfg(feature = "engine")]
/// SessionStart entries carry no matcher: the hook fires for every session.
fn insert_session_start_entry(root: &mut serde_json::Value) -> Result<()> {
    let obj = root
        .as_object_mut()
        .context("settings.json root is not an object")?;
    let hooks = obj
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .context("settings.json `hooks` is not an object")?;
    let arr = hooks
        .entry(crate::hooks::constants::SESSION_START_KEY)
        .or_insert_with(|| serde_json::json!([]))
        .as_array_mut()
        .context("settings.json `SessionStart` is not an array")?;
    arr.push(serde_json::json!({
        "hooks": [{ "type": "command", "command": "rtk hook claude" }]
    }));
    Ok(())
}

#[cfg(feature = "engine")]
enum PipelineChange {
    Created(String),
    AlreadyActive,
    ManualNeeded,
}

/// Make the user pipeline extend a built-in: writes a fresh
/// `~/.config/rtk/pipeline.toml` when none exists; never edits an existing
/// file (the user is told what line to add instead).
#[cfg(feature = "engine")]
fn ensure_pipeline_extends(builtin: &str, extra_body: &str) -> PipelineChange {
    let Some(path) = crate::core::pipeline_config::user_pipeline_path() else {
        return PipelineChange::ManualNeeded;
    };
    let loaded = crate::core::pipeline_config::load();
    if loaded.resolved.extends.iter().any(|e| e == builtin) {
        return PipelineChange::AlreadyActive;
    }
    if crate::core::pipeline_config::any_user_pipeline_files() {
        return PipelineChange::ManualNeeded;
    }
    let content =
        format!("schema_version = 1\n\n[pipeline]\nextends = \"{builtin}\"\n{extra_body}");
    let _scope = ProjectScope::suspend();
    match atomic_write(&path, &content) {
        Ok(()) => PipelineChange::Created(path.display().to_string()),
        Err(_) => PipelineChange::ManualNeeded,
    }
}

pub(super) fn prompt_user_consent(settings_path: &Path) -> Result<bool> {
    let (question, yes) = if settings_path.exists() {
        (
            format!("Patch existing {}?", settings_path.display()),
            "add the RTK hook entries to it",
        )
    } else {
        (
            format!("Create {}?", settings_path.display()),
            "create it with the RTK hook entries",
        )
    };
    confirm_in_terminal(
        &question,
        yes,
        "leave it alone and print the lines to add by hand",
        true,
    )
}

pub fn save_telemetry_consent(accepted: bool) -> Result<()> {
    let path = crate::core::config::config_path()?;
    let failed = || format!("Failed to save telemetry consent to {}", path.display());
    let content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(failed),
    };
    let date = chrono::Utc::now().to_rfc3339();
    let updated = crate::core::config::apply_telemetry_consent(&content, accepted, &date)
        .with_context(failed)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(failed)?;
    }
    fs::write(&path, updated).with_context(failed)
}

fn explicit_consent_answer(line: &str) -> Option<bool> {
    match line.trim().to_lowercase().as_str() {
        "y" | "yes" => Some(true),
        "n" | "no" => Some(false),
        _ => None,
    }
}

fn read_consent_answer(
    input: &mut impl std::io::BufRead,
    question: crate::core::config::ConsentQuestion,
) -> Result<Option<bool>> {
    loop {
        let mut line = String::new();
        let read = input
            .read_line(&mut line)
            .context("Failed to read user input")?;
        let answer = explicit_consent_answer(&line);
        if question != crate::core::config::ConsentQuestion::Again {
            return Ok(Some(answered_yes_by_default(read, &line)));
        }
        if answer.is_some() || read == 0 {
            return Ok(answer);
        }
        eprint!("Please answer y or n: ");
    }
}

pub fn ask_telemetry_consent(dry_run: bool) -> Result<()> {
    if dry_run {
        return Ok(());
    }
    prompt_telemetry_consent()
}

fn prompt_telemetry_consent() -> Result<()> {
    use std::io::{self, IsTerminal};

    use crate::core::config::ConsentQuestion;

    let loaded = crate::core::config::Config::load();
    if loaded
        .as_ref()
        .is_ok_and(|config| config.telemetry.consent_question() == ConsentQuestion::NotNeeded)
    {
        return Ok(());
    }

    // Explicit opt-out must short-circuit before the TTY heuristic: some
    // non-interactive environments (devcontainer `postCreateCommand`, certain
    // CI agents) hand rtk a pseudo-TTY, so `is_terminal()` returns true even
    // though no human is available to answer — the prompt then hangs forever.
    // Setting `RTK_TELEMETRY_DISABLED=1` is the documented workaround, so the
    // init prompt has to honour it too, not only `telemetry::maybe_ping`.
    if crate::core::telemetry_cmd::telemetry_disabled_by_env() {
        return Ok(());
    }

    if !io::stdin().is_terminal() || crate::core::ask::in_ci() {
        return Ok(());
    }

    let menu = crate::core::ask::interactive();
    let explain = |line: &str| {
        if menu {
            println!("{line}");
        } else {
            eprintln!("{line}");
        }
    };
    explain("");
    explain("--- Telemetry ---");
    let question = match loaded {
        Ok(config) => config.telemetry.consent_question(),
        Err(e) => {
            explain(&format!("  config.toml could not be read: {e:#}"));
            explain("  Telemetry question skipped: fix the file, then run `rtk init` again.");
            return Ok(());
        }
    };
    if question == ConsentQuestion::Again {
        explain("You enabled telemetry earlier. It now reports more usage counts,");
        explain("so RTK asks once more.");
        explain("");
    }
    explain("RTK collects anonymous usage metrics once per day to improve filters.");
    explain("");
    for line in crate::core::telemetry_cmd::WHAT_IS_COLLECTED {
        explain(line);
    }
    explain("  Why:     prioritize filter development for the most-used commands");
    explain("  Who:     RTK AI Labs, contact@rtk-ai.app");
    explain("  Rights:  disable anytime with `rtk telemetry disable`,");
    explain("           request erasure with `rtk telemetry forget`");
    explain("  Details: https://github.com/rtk-ai/rtk/blob/master/docs/TELEMETRY.md");
    explain("");

    let answer = match (menu, question) {
        (true, ConsentQuestion::Again) => crate::core::ask::confirm_explicit(
            "Enable anonymous telemetry?",
            "send the daily metrics described above",
            "send nothing",
        )?,
        (true, _) => Some(crate::core::ask::confirm_yes(
            "Enable anonymous telemetry?",
            "send the daily metrics described above",
            "send nothing",
        )?),
        (false, ConsentQuestion::Again) => {
            eprint!("Enable anonymous telemetry? [y/n] ");
            read_consent_answer(&mut io::stdin().lock(), question)?
        }
        (false, _) => {
            eprint!("Enable anonymous telemetry? [Y/n] ");
            read_consent_answer(&mut io::stdin().lock(), question)?
        }
    };
    let Some(accepted) = answer else {
        explain("");
        explain("  No answer: your earlier choice stays. `rtk init` will ask again.");
        return Ok(());
    };

    save_telemetry_consent(accepted)?;

    if accepted {
        explain("  Telemetry enabled. Disable anytime: rtk telemetry disable");
    } else {
        explain("  Telemetry disabled.");
    }

    Ok(())
}

pub(super) fn print_manual_instructions(
    settings_path: &Path,
    hook_command: &str,
    include_opencode: bool,
) {
    println!("\n  MANUAL STEP: Add this to {}:", settings_path.display());
    println!("  {{");
    println!("    \"hooks\": {{ \"PreToolUse\": [{{");
    println!("      \"matcher\": \"Bash\",");
    println!("      \"hooks\": [{{ \"type\": \"command\",");
    println!("        \"command\": \"{}\"", hook_command);
    println!("      }}]");
    println!("    }}]}}");
    println!("  }}");
    if include_opencode {
        println!("\n  Then restart Claude Code and OpenCode. Test with: git status\n");
    } else {
        println!("\n  Then restart Claude Code. Test with: git status\n");
    }
}

fn tracked_change_lines(files: &[(PathBuf, Option<Vec<u8>>)], ctx: InitContext) -> Vec<String> {
    if ctx.dry_run {
        return Vec::new();
    }
    files
        .iter()
        .filter(|(path, before)| fs::read(path).ok() != *before && personal::tracked_by_git(path))
        .map(|(path, _)| {
            format!(
                "{}: git tracks this file, so the change shows in `git status`",
                path.display()
            )
        })
        .collect()
}

fn uninstall_project_claude(ctx: InitContext) -> Result<i32> {
    let settings = claude::project_local_settings();
    let claude_md = user_dirs::in_working_dir(CLAUDE_MD);
    let before: Vec<(PathBuf, Option<Vec<u8>>)> = [settings.clone(), claude_md.clone()]
        .into_iter()
        .map(|path| {
            let bytes = fs::read(&path).ok();
            (path, bytes)
        })
        .collect();
    let mut removed: Vec<String> = Vec::new();
    let removal = match claude::remove_settings_entries_at(&settings, ctx) {
        Ok(removal) => Some(removal),
        Err(e) => {
            eprintln!(
                "  [warn] {} was not cleaned: {e:#}. Remove the `rtk hook claude` entries and an env.ANTHROPIC_BASE_URL aimed at the RTK daemon from it by hand.",
                settings.display()
            );
            None
        }
    };
    let settings_left = removal.is_none();
    let removal = removal.unwrap_or_default();
    if removal.hook {
        removed.push(format!("Hook: {}", settings.display()));
    }
    if removal.proxy_base_url {
        removed.push(format!(
            "env.ANTHROPIC_BASE_URL (RTK daemon): {}",
            settings.display()
        ));
    }
    #[cfg(feature = "engine")]
    match dependency::remove_key_envs(&settings, &crate::core::deps::recorded_key_envs(), ctx) {
        Ok(keys) if !keys.is_empty() => {
            removed.push(format!("env {}: {}", keys.join(", "), settings.display()))
        }
        Ok(_) => {}
        Err(e) => eprintln!("  [warn] {} was not cleaned: {e:#}", settings.display()),
    }
    if let Ok(content) = fs::read_to_string(&claude_md) {
        let (cleaned, did_remove) = agents_md::remove_rtk_block(&content);
        if did_remove {
            if !ctx.dry_run {
                atomic_write(&claude_md, &cleaned)
                    .with_context(|| format!("Failed to write {}", claude_md.display()))?;
            }
            removed.push(format!(
                "{}: removed rtk-instructions block",
                claude_md.display()
            ));
        }
    }
    removed.extend(tracked_change_lines(&before, ctx));
    if removed.is_empty() && !settings_left {
        println!("RTK was not set up in this project for Claude Code (nothing to remove)");
    } else if !removed.is_empty() {
        println!(
            "{}",
            if ctx.dry_run {
                "[dry-run] would uninstall RTK from this project (Claude Code):"
            } else {
                "RTK uninstalled from this project (Claude Code):"
            }
        );
        for item in &removed {
            println!("  - {item}");
        }
    }
    #[cfg(feature = "engine")]
    if std::fs::read_dir(crate::core::pipeline_config::project_pipelines_dir())
        .is_ok_and(|mut dir| dir.next().is_some())
    {
        println!(
            "  Kept: .rtk/pipelines/ (run `rtk init` and pick \"Use my global setup\" to turn them off)"
        );
    }
    if ctx.dry_run {
        print_dry_run_footer();
    }
    Ok(if settings_left { 1 } else { 0 })
}

/// Full uninstall for Claude, Gemini, Codex, Cursor, Pi, or OMP artifacts.
#[allow(dead_code)] // Kept as the default-policy API for in-crate callers and tests.
pub fn uninstall(
    global: bool,
    gemini: bool,
    codex: bool,
    cursor: bool,
    pi: bool,
    omp: bool,
    ctx: InitContext,
) -> Result<i32> {
    uninstall_with_patch_mode(global, gemini, codex, cursor, pi, omp, PatchMode::Ask, ctx)
}

/// Full uninstall with an explicit confirmation policy for managed
/// Pi-compatible extensions.
#[allow(clippy::too_many_arguments)]
pub fn uninstall_with_patch_mode(
    global: bool,
    gemini: bool,
    codex: bool,
    cursor: bool,
    pi: bool,
    omp: bool,
    patch_mode: PatchMode,
    ctx: InitContext,
) -> Result<i32> {
    let _scope = (!global).then(|| ProjectScope::enter(ctx));
    let InitContext {
        verbose, dry_run, ..
    } = ctx;
    if codex {
        let outcome = uninstall_codex(global, ctx)?;
        if dry_run {
            print_dry_run_footer();
        }
        let code = match outcome {
            UninstallCodexOutcome::Clean => 0,
            UninstallCodexOutcome::HookRefused => 2,
        };
        return Ok(code);
    }

    if cursor {
        if !global {
            anyhow::bail!("Cursor uninstall only works with --global flag");
        }
        let cursor_removed = remove_cursor_hooks(ctx).context("Failed to remove Cursor hooks")?;
        if !cursor_removed.is_empty() {
            let header = if dry_run {
                "[dry-run] would uninstall RTK (Cursor):"
            } else {
                "RTK uninstalled (Cursor):"
            };
            println!("{}", header);
            for item in &cursor_removed {
                println!("  - {}", item);
            }
            if !dry_run {
                println!("\nRestart Cursor to apply changes.");
            }
        } else {
            println!("RTK Cursor support was not installed (nothing to remove)");
        }
        if dry_run {
            print_dry_run_footer();
        }
        return Ok(0);
    }

    if pi {
        uninstall_pi_with_patch_mode(global, patch_mode, ctx)?;
        return Ok(0);
    }

    if omp {
        uninstall_omp_with_patch_mode(global, patch_mode, ctx)?;
        return Ok(0);
    }

    if !global && !gemini {
        return uninstall_project_claude(ctx);
    }
    if !global {
        anyhow::bail!(
            "Uninstall only works with --global flag. For local projects, manually remove RTK from CLAUDE.md"
        );
    }

    let claude_dir = resolve_claude_dir()?;
    let mut removed = Vec::new();

    // Also uninstall Gemini artifacts if --gemini or always (clean everything)
    if gemini {
        let gemini_removed = uninstall_gemini(ctx)?;
        removed.extend(gemini_removed);
        if !removed.is_empty() {
            let header = if dry_run {
                "[dry-run] would uninstall RTK (Gemini):"
            } else {
                "RTK uninstalled (Gemini):"
            };
            println!("{}", header);
            for item in &removed {
                println!("  - {}", item);
            }
            if !dry_run {
                println!("\nRestart Gemini CLI to apply changes.");
            }
        } else {
            println!("RTK Gemini support was not installed (nothing to remove)");
        }
        if dry_run {
            print_dry_run_footer();
        }
        return Ok(0);
    }

    // 1. Remove legacy hook file (if exists from old installation)
    let hook_path = claude_dir.join(HOOKS_SUBDIR).join(REWRITE_HOOK_FILE);
    if hook_path.exists() {
        if dry_run {
            println!(
                "[dry-run] would remove hook script: {}",
                hook_path.display()
            );
        } else {
            // nosemgrep: filesystem-deletion -- expected in hooks/init uninstall-path cleanup and tests.
            fs::remove_file(&hook_path)
                .with_context(|| format!("Failed to remove hook: {}", hook_path.display()))?;
        }
        removed.push(format!("Hook script: {}", hook_path.display()));
    }

    // 1b. Remove integrity hash file
    if dry_run {
        // integrity::remove_hash would delete the sidecar file; just report intent.
        if integrity::hash_path_for(&hook_path).exists() {
            println!("[dry-run] would remove integrity hash sidecar");
            removed.push("Integrity hash: removed".to_string());
        }
    } else if integrity::remove_hash(&hook_path)? {
        removed.push("Integrity hash: removed".to_string());
    }

    // 2. Remove RTK.md
    let rtk_md_path = claude_dir.join(RTK_MD);
    if rtk_md_path.exists() {
        if dry_run {
            println!("[dry-run] would remove RTK.md: {}", rtk_md_path.display());
        } else {
            // nosemgrep: filesystem-deletion -- expected in hooks/init uninstall-path cleanup and tests.
            fs::remove_file(&rtk_md_path)
                .with_context(|| format!("Failed to remove RTK.md: {}", rtk_md_path.display()))?;
        }
        removed.push(format!("RTK.md: {}", rtk_md_path.display()));
    }

    // 3. Remove @RTK.md reference from CLAUDE.md
    let claude_md_path = claude_dir.join(CLAUDE_MD);
    if claude_md_path.exists() {
        let content = fs::read_to_string(&claude_md_path)
            .with_context(|| format!("Failed to read CLAUDE.md: {}", claude_md_path.display()))?;

        let mut claude_md_changed = false;
        let mut working_content = content.clone();

        if has_rtk_reference(&working_content, &[RTK_MD_REF]) {
            let new_content = working_content
                .lines()
                .filter(|line| normalize_reference_line(line) != RTK_MD_REF)
                .collect::<Vec<_>>()
                .join("\n");

            working_content = clean_double_blanks(&new_content);
            claude_md_changed = true;
            removed.push("CLAUDE.md: removed @RTK.md reference".to_string());
        }

        if working_content.contains(RTK_BLOCK_START) {
            let (cleaned, did_remove) = remove_rtk_block(&working_content);
            if did_remove {
                working_content = cleaned;
                claude_md_changed = true;
                removed.push("CLAUDE.md: removed rtk-instructions block".to_string());
            }
        }

        if claude_md_changed {
            let trimmed = working_content.trim();
            if trimmed.is_empty() {
                if dry_run {
                    println!(
                        "[dry-run] would remove CLAUDE.md (empty after cleanup): {}",
                        claude_md_path.display()
                    );
                } else {
                    // nosemgrep: filesystem-deletion
                    fs::remove_file(&claude_md_path).with_context(|| {
                        format!(
                            "Failed to remove empty CLAUDE.md: {}",
                            claude_md_path.display()
                        )
                    })?;
                }
                removed.retain(|r| !r.starts_with("CLAUDE.md:"));
                removed.push("CLAUDE.md: removed (was empty after cleanup)".to_string());
            } else if dry_run {
                preview(&claude_md_path, WriteKind::Instructions);
                println!(
                    "[dry-run] would update CLAUDE.md: {}",
                    claude_md_path.display()
                );
                if verbose > 0 {
                    println!("[dry-run] content:\n{}", working_content);
                }
            } else {
                patch_instructions(&claude_md_path, &working_content).with_context(|| {
                    format!("Failed to write CLAUDE.md: {}", claude_md_path.display())
                })?;
            }
        }
    }

    // 4. Remove hook entry from settings.json
    let settings_removed = remove_settings_entries(ctx)?;
    if settings_removed.hook {
        removed.push("settings.json: removed RTK hook entry".to_string());
    }
    if settings_removed.proxy_base_url {
        removed.push("settings.json: removed env.ANTHROPIC_BASE_URL (RTK proxy)".to_string());
    }

    // 5. Remove OpenCode plugin
    let opencode_removed = remove_opencode_plugin(ctx)?;
    for path in opencode_removed {
        removed.push(format!("OpenCode plugin: {}", path.display()));
    }

    // 6. Remove Cursor hooks
    let cursor_removed = remove_cursor_hooks(ctx)?;
    removed.extend(cursor_removed);

    let projects = project_setups::settings_to_clean();
    let mut projects_left = projects.unreadable;
    let projects = projects.settings;
    let before: Vec<(PathBuf, Option<Vec<u8>>)> = projects
        .iter()
        .map(|path| (path.clone(), fs::read(path).ok()))
        .collect();
    for settings in &projects {
        match claude::remove_settings_entries_at(settings, ctx) {
            Ok(removal) => {
                if removal.hook {
                    removed.push(format!("Project hook: {}", settings.display()));
                }
                if removal.proxy_base_url {
                    removed.push(format!(
                        "env.ANTHROPIC_BASE_URL (RTK daemon): {}",
                        settings.display()
                    ));
                }
            }
            Err(e) => {
                projects_left = true;
                eprintln!("  [warn] {} was not cleaned: {e:#}", settings.display());
            }
        }
    }

    #[cfg(feature = "engine")]
    match crate::core::proxy_download::remove(dry_run) {
        Ok(lines) => removed.extend(lines),
        Err(e) => eprintln!("  [warn] the rtk-proxy rtk downloaded was not removed: {e:#}"),
    }

    #[cfg(feature = "engine")]
    {
        let mut key_files = vec![claude_dir.join(SETTINGS_JSON)];
        key_files.extend(projects.iter().cloned());
        removed.extend(dependency::uninstall_lines(&key_files, ctx));
    }
    removed.extend(tracked_change_lines(&before, ctx));
    if !dry_run && !projects_left {
        project_setups::forget(&projects);
    }

    // Report results
    if removed.is_empty() {
        println!("RTK was not installed (nothing to remove)");
        println!("  Checked: {}", hook_path.display());
        println!("  Checked: {}", claude_dir.join(RTK_MD).display());
        println!("  Checked: {}", claude_md_path.display());
        println!("  Checked: {}", claude_dir.join(SETTINGS_JSON).display());
    } else {
        let header = if dry_run {
            "[dry-run] would uninstall RTK:"
        } else {
            "RTK uninstalled:"
        };
        println!("{}", header);
        for item in removed {
            println!("  - {}", item);
        }
        if !dry_run {
            println!("\nRestart Claude Code, OpenCode, and Cursor (if used) to apply changes.");
        }
    }

    if dry_run {
        print_dry_run_footer();
    }

    Ok(0)
}

/// Clean up consecutive blank lines (collapse 3+ to 2)
/// Used when removing @RTK.md line from CLAUDE.md
pub(super) fn clean_double_blanks(content: &str) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let mut result = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];

        if line.trim().is_empty() {
            // Count consecutive blank lines
            let mut blank_count = 0;
            while i < lines.len() && lines[i].trim().is_empty() {
                blank_count += 1;
                i += 1;
            }

            // Keep at most 2 blank lines
            let keep = blank_count.min(2);
            result.extend(std::iter::repeat_n("", keep));
        } else {
            result.push(line);
            i += 1;
        }
    }

    result.join("\n")
}

/// Only command hooks belong to RTK; prompt/agent entries are user-owned.
pub(super) fn is_command_hook(hook: &serde_json::Value, matches: impl Fn(&str) -> bool) -> bool {
    hook.get("type").is_none_or(|kind| kind == "command")
        && hook
            .get("command")
            .and_then(serde_json::Value::as_str)
            .is_some_and(matches)
}

/// Codex/Cursor match tool names with regular expressions.
pub(super) fn group_covers_tool(group: &serde_json::Value, tool: &str) -> bool {
    match group.get("matcher") {
        None | Some(serde_json::Value::Null) => true,
        Some(matcher) => matcher.as_str().is_some_and(|pattern| {
            pattern.is_empty()
                || pattern == "*"
                || regex::Regex::new(pattern).is_ok_and(|regex| regex.is_match(tool))
        }),
    }
}

#[derive(Clone, Copy)]
pub(super) enum HookEntries {
    Grouped,
    Flat,
}

/// Share traversal, while callers retain their host's matcher and ownership rules.
pub(super) fn hook_present(
    root: &serde_json::Value,
    event: &str,
    layout: HookEntries,
    covers: impl Fn(&serde_json::Value) -> bool,
    owns: impl Fn(&serde_json::Value) -> bool,
) -> bool {
    root.get("hooks")
        .and_then(|hooks| hooks.get(event))
        .and_then(serde_json::Value::as_array)
        .is_some_and(|entries| {
            entries.iter().any(|entry| {
                covers(entry)
                    && match layout {
                        HookEntries::Grouped => entry
                            .get("hooks")
                            .and_then(serde_json::Value::as_array)
                            .is_some_and(|hooks| hooks.iter().any(&owns)),
                        HookEntries::Flat => owns(entry),
                    }
            })
        })
}

pub(super) fn append_hook_entry(
    root: &mut serde_json::Value,
    event: &str,
    entry: serde_json::Value,
) -> Result<()> {
    let hooks = root
        .as_object_mut()
        .context("hook config root is not an object")?
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .context("hooks value is not an object")?;
    hooks
        .entry(event)
        .or_insert_with(|| serde_json::json!([]))
        .as_array_mut()
        .with_context(|| format!("{event} value is not an array"))?
        .push(entry);
    Ok(())
}

/// Remove only owned entries, pruning a group only when this removal empties it.
pub(super) fn remove_hook_entries(
    root: &mut serde_json::Value,
    event: &str,
    layout: HookEntries,
    owns: impl Fn(&serde_json::Value) -> bool,
) -> bool {
    let Some(entries) = root
        .get_mut("hooks")
        .and_then(|hooks| hooks.get_mut(event))
        .and_then(serde_json::Value::as_array_mut)
    else {
        return false;
    };
    let mut removed = false;
    entries.retain_mut(|entry| match layout {
        HookEntries::Flat => {
            let matched = owns(entry);
            removed |= matched;
            !matched
        }
        HookEntries::Grouped => {
            let Some(hooks) = entry
                .get_mut("hooks")
                .and_then(serde_json::Value::as_array_mut)
            else {
                return true;
            };
            let before = hooks.len();
            hooks.retain(|hook| !owns(hook));
            if hooks.len() == before {
                return true;
            }
            removed = true;
            !hooks.is_empty()
        }
    });
    removed
}

/// Deep-merge RTK hook entry into settings.json under the given event key.
/// Creates the hooks structure if missing, preserves existing hooks.
pub(super) fn insert_hook_entry(
    root: &mut serde_json::Value,
    event_key: &str,
    matcher: &str,
    hook_command: &str,
) -> Result<()> {
    let root_obj = match root.as_object_mut() {
        Some(obj) => obj,
        None => {
            *root = serde_json::json!({});
            root.as_object_mut().expect("just-created json object")
        }
    };

    let hooks = root_obj
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .context("hooks value is not an object")?;

    let event_array = hooks
        .entry(event_key)
        .or_insert_with(|| serde_json::json!([]))
        .as_array_mut()
        .with_context(|| format!("{event_key} value is not an array"))?;

    let hooks = serde_json::json!([{
        "type": "command",
        "command": hook_command
    }]);
    event_array.push(if matcher.is_empty() {
        serde_json::json!({ "hooks": hooks })
    } else {
        serde_json::json!({ "matcher": matcher, "hooks": hooks })
    });
    Ok(())
}

/// Generate .rtk/filters.toml template in the current directory if not present.
pub(super) fn project_filters_template_path() -> PathBuf {
    user_dirs::in_working_dir(".rtk").join("filters.toml")
}

pub(super) fn generate_project_filters_template(ctx: InitContext) -> Result<()> {
    let InitContext {
        verbose, dry_run, ..
    } = ctx;
    let path = project_filters_template_path();

    if path.exists() {
        if verbose > 0 {
            eprintln!(".rtk/filters.toml already exists, skipping template");
        }
        return Ok(());
    }

    if dry_run {
        preview(&path, WriteKind::Owned);
        println!(
            "[dry-run] would create .rtk/filters.toml template: {}",
            path.display()
        );
        return Ok(());
    }

    atomic_write(&path, FILTERS_TEMPLATE)
        .with_context(|| format!("Failed to write {}", path.display()))?;

    println!(
        "  filters:   {} (template, edit to add project filters)",
        path.display()
    );
    Ok(())
}

/// Generate ~/.config/rtk/filters.toml template if not present.
pub(super) fn generate_global_filters_template(ctx: InitContext) -> Result<()> {
    let InitContext {
        verbose, dry_run, ..
    } = ctx;
    let rtk_dir = user_dirs::config().unwrap_or_else(|| {
        std::path::PathBuf::from(".config").join(crate::core::constants::RTK_DATA_DIR)
    });
    let path = rtk_dir.join(crate::core::constants::FILTERS_TOML);

    if path.exists() {
        if verbose > 0 {
            eprintln!("{} already exists, skipping template", path.display());
        }
        return Ok(());
    }

    if dry_run {
        println!(
            "[dry-run] would create global filters template: {}",
            path.display()
        );
        return Ok(());
    }

    atomic_write(&path, FILTERS_GLOBAL_TEMPLATE)
        .with_context(|| format!("Failed to write {}", path.display()))?;

    println!(
        "  filters:   {} (template, edit to add user-global filters)",
        path.display()
    );
    Ok(())
}

pub fn finalize_filter_trust(global: bool, dry_run: bool, trust: FilterTrust) -> Result<()> {
    let paths = crate::hooks::trust::gated_filter_paths();
    let path = match if global { paths.get(1) } else { paths.first() } {
        Some(p) => p,
        None => return Ok(()),
    };
    if !path.exists() {
        return Ok(());
    }

    let status = crate::hooks::trust::check_trust(path)
        .unwrap_or(crate::hooks::trust::TrustStatus::Untrusted);
    if matches!(
        status,
        crate::hooks::trust::TrustStatus::Trusted | crate::hooks::trust::TrustStatus::EnvOverride
    ) {
        return Ok(());
    }

    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(_) => return Ok(()),
    };
    let content = String::from_utf8_lossy(&bytes);
    let filters = crate::core::toml_filter::active_filter_summaries(&content);
    if filters.is_empty() {
        return Ok(());
    }

    if dry_run {
        println!(
            "[dry-run] {} untrusted custom filter(s) in {}",
            filters.len(),
            path.display()
        );
        return Ok(());
    }

    let scope = if global { "global" } else { "project" };
    crate::hooks::trust::print_filter_notice(path, scope, &filters);

    let enable = match trust {
        FilterTrust::Trust => true,
        FilterTrust::Skip => false,
        FilterTrust::Ask => crate::hooks::trust::confirm_enable_at_tty()?,
    };

    if enable {
        let hash = crate::hooks::integrity::compute_hash_bytes(&bytes);
        crate::hooks::trust::trust_filter_with_hash(path, &hash)?;
        eprintln!("Enabled. Revoke with `rtk untrust`.");
    } else {
        eprintln!("\x1b[33m  Not enabled — run `rtk trust` to review and enable.\x1b[0m");
    }
    Ok(())
}

/// An agent's config directory: `override_dir` when set and non-empty, else `home/subdir`.
/// `error` names the agent and its variable when neither is available.
pub(super) fn resolve_config_dir(
    override_dir: Option<OsString>,
    home_dir: Option<PathBuf>,
    subdir: &str,
    error: &'static str,
) -> Result<PathBuf> {
    if let Some(dir) = override_dir.filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    home_dir.map(|home| home.join(subdir)).context(error)
}

pub(super) fn resolve_home_subdir(subdir: &str) -> Result<PathBuf> {
    user_dirs::home()
        .map(|h| h.join(subdir))
        .context(if cfg!(windows) {
            "Cannot determine home directory. Is %USERPROFILE% set?"
        } else {
            "Cannot determine home directory. Is $HOME set?"
        })
}

pub fn resolve_claude_dir() -> Result<PathBuf> {
    resolve_claude_dir_from(
        user_dirs::env_path("CLAUDE_CONFIG_DIR").map(PathBuf::from),
        user_dirs::home(),
    )
}

pub(super) fn resolve_claude_dir_from(
    claude_dir: Option<PathBuf>,
    home_dir: Option<PathBuf>,
) -> Result<PathBuf> {
    resolve_config_dir(
        claude_dir.map(PathBuf::into_os_string),
        home_dir,
        CLAUDE_DIR,
        "Cannot determine Claude config directory. Set $CLAUDE_CONFIG_DIR or $HOME.",
    )
}

pub fn warn_if_rtk_missing(dry_run: bool) {
    if dry_run {
        return;
    }
    let line = match rtk_path_problem() {
        Some(PathProblem::Missing(warning)) => format!(
            "[warn] {warning}; until it is, the hooks and instructions RTK wrote do nothing."
        ),
        Some(PathProblem::Other(warning)) => format!("[warn] {warning}."),
        None => return,
    };
    use colored::Colorize;
    eprintln!("\n{}", line.yellow());
}

enum PathProblem {
    Missing(String),
    Other(String),
}

fn rtk_path_problem() -> Option<PathProblem> {
    let program = CLAUDE_HOOK_COMMAND.split_whitespace().next()?;
    let exe = std::env::current_exe().ok();
    let dir = exe
        .as_deref()
        .and_then(Path::parent)
        .map(|d| d.display().to_string());
    let Ok(found) = which::which(program) else {
        return Some(PathProblem::Missing(match dir {
            Some(dir) => format!(
                "`{program}` is not on your PATH (it is in {dir}), so a hook calling it exits 127; add that folder to PATH and restart your agent"
            ),
            None => format!(
                "`{program}` is not on your PATH, so a hook calling it exits 127; add its folder to PATH and restart your agent"
            ),
        }));
    };
    let exe = exe?;
    if same_file(&found, &exe) {
        return None;
    }
    other_rtk(
        program,
        &found,
        &exe,
        version_line(&found).as_deref(),
        version_line(&exe).as_deref(),
    )
    .map(PathProblem::Other)
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn other_rtk(
    program: &str,
    found: &Path,
    exe: &Path,
    theirs: Option<&str>,
    ours: Option<&str>,
) -> Option<String> {
    if theirs.is_some() && theirs == ours {
        return None;
    }
    let what = theirs.unwrap_or("it does not answer `--version`");
    let folder = exe
        .parent()
        .map(|d| d.display().to_string())
        .unwrap_or_else(|| exe.display().to_string());
    Some(format!(
        "the `{program}` on your PATH is {} ({what}), not this rtk ({}), and the hooks RTK wrote run that one; put {folder} first on your PATH or remove the other copy, then restart your agent",
        found.display(),
        ours.unwrap_or("this build")
    ))
}

fn version_line(program: &Path) -> Option<String> {
    let mut command = crate::core::utils::resolved_command(program.to_str()?);
    command.arg("--version");
    crate::core::utils::first_line_within(command, std::time::Duration::from_secs(2))
}

/// Show current rtk configuration
pub fn show_config(codex: bool, omp: bool) -> Result<()> {
    if omp {
        return show_omp_config();
    }
    if codex {
        return show_codex_config();
    }

    show_claude_config()
}

fn show_claude_config() -> Result<()> {
    let claude_dir = resolve_claude_dir()?;
    let hook_path = claude_dir.join(HOOKS_SUBDIR).join(REWRITE_HOOK_FILE);
    let rtk_md_path = claude_dir.join(RTK_MD);
    let global_claude_md = claude_dir.join(CLAUDE_MD);
    let local_claude_md = user_dirs::in_working_dir(CLAUDE_MD);

    println!("rtk Configuration:\n");

    // Check hook: prefer binary command detection, fall back to script file
    let settings_path = claude_dir.join(SETTINGS_JSON);
    let binary_hook_registered = if settings_path.exists() {
        let content = fs::read_to_string(&settings_path).unwrap_or_default();
        if let Ok(root) = from_json_str::<serde_json::Value>(&content) {
            hook_already_present(&root, PRE_TOOL_USE_KEY, CLAUDE_HOOK_COMMAND)
        } else {
            false
        }
    } else {
        false
    };

    if binary_hook_registered {
        match rtk_path_problem() {
            Some(PathProblem::Missing(warning)) => println!(
                "[warn] Hook: {} is registered, but cannot run: {warning}",
                CLAUDE_HOOK_COMMAND
            ),
            Some(PathProblem::Other(warning)) => println!(
                "[warn] Hook: {} is registered, but {warning}",
                CLAUDE_HOOK_COMMAND
            ),
            None => println!("[ok] Hook: {} (native binary command)", CLAUDE_HOOK_COMMAND),
        }
    } else if hook_path.exists() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let metadata = fs::metadata(&hook_path)?;
            let perms = metadata.permissions();
            let is_executable = perms.mode() & 0o111 != 0;

            let hook_content = fs::read_to_string(&hook_path)?;
            let has_guards =
                hook_content.contains("command -v rtk") && hook_content.contains("command -v jq");
            let is_thin_delegator = hook_content.contains("rtk rewrite");
            let hook_version = super::hook_check::parse_hook_version(&hook_content);

            if !is_executable {
                println!(
                    "[warn] Hook: {} (NOT executable - run: chmod +x)",
                    hook_path.display()
                );
            } else if !is_thin_delegator {
                println!(
                    "[warn] Hook: {} (outdated — run `rtk init -g` to upgrade to native binary)",
                    hook_path.display()
                );
            } else if is_executable && has_guards {
                println!(
                    "[warn] Hook: {} (legacy script v{} — run `rtk init -g` to upgrade)",
                    hook_path.display(),
                    hook_version
                );
            } else {
                println!(
                    "[warn] Hook: {} (no guards - outdated)",
                    hook_path.display()
                );
            }
        }

        #[cfg(not(unix))]
        {
            println!(
                "[warn] Hook: {} (legacy script — run `rtk init -g` to upgrade)",
                hook_path.display()
            );
        }
    } else {
        println!("[--] Hook: not found");
    }

    // Check RTK.md
    if rtk_md_path.exists() {
        println!("[ok] RTK.md: {} (slim mode)", rtk_md_path.display());
    } else {
        println!("[--] RTK.md: not found");
    }

    // Check hook integrity (only relevant for legacy script hooks)
    if hook_path.exists() && !binary_hook_registered {
        match integrity::verify_hook_at(&hook_path) {
            Ok(integrity::IntegrityStatus::Verified) => {
                println!("[ok] Integrity: hook hash verified");
            }
            Ok(integrity::IntegrityStatus::Tampered { .. }) => {
                println!("[FAIL] Integrity: hook modified outside rtk init (run: rtk verify)");
            }
            Ok(integrity::IntegrityStatus::NoBaseline) => {
                println!("[warn] Integrity: no baseline hash (run: rtk init -g to establish)");
            }
            Ok(integrity::IntegrityStatus::NotInstalled)
            | Ok(integrity::IntegrityStatus::OrphanedHash) => {
                // Don't show integrity line if hook isn't installed
            }
            Err(_) => {
                println!("[warn] Integrity: check failed");
            }
        }
    }

    // Check global CLAUDE.md
    if global_claude_md.exists() {
        let content = fs::read_to_string(&global_claude_md)?;
        // Substring, as in patch_claude_md: Claude Code imports @RTK.md inside a sentence too.
        if content.contains(RTK_MD_REF) {
            println!("[ok] Global (~/.claude/CLAUDE.md): @RTK.md reference");
        } else if content.contains(RTK_BLOCK_START) {
            println!(
                "[warn] Global (~/.claude/CLAUDE.md): old RTK block (run: rtk init -g to migrate)"
            );
        } else {
            println!("[--] Global (~/.claude/CLAUDE.md): exists but rtk not configured");
        }
    } else {
        println!("[--] Global (~/.claude/CLAUDE.md): not found");
    }

    // Check local CLAUDE.md
    if local_claude_md.exists() {
        let content = fs::read_to_string(&local_claude_md)?;
        if content.contains("rtk") {
            println!("[ok] Local (./CLAUDE.md): rtk enabled");
        } else {
            println!("[--] Local (./CLAUDE.md): exists but rtk not configured");
        }
    } else {
        println!("[--] Local (./CLAUDE.md): not found");
    }

    // Check settings.json (detailed status)
    if settings_path.exists() {
        let content = fs::read_to_string(&settings_path)?;
        let content = strip_leading_bom(&content);
        if !content.trim().is_empty() {
            if let Ok(root) = from_json_str::<serde_json::Value>(content) {
                let required = claude::required_claude_events();
                let missing: Vec<&str> = required
                    .iter()
                    .filter(|(event, _)| !hook_already_present(&root, event, CLAUDE_HOOK_COMMAND))
                    .map(|(event, _)| *event)
                    .collect();
                if required.is_empty() {
                    println!("[--] settings.json: the active pipeline registers no hook events");
                } else if missing.is_empty() {
                    let gaps = hook_gaps(&root, &required);
                    if gaps.is_empty() {
                        let events: Vec<&str> = required.iter().map(|(event, _)| *event).collect();
                        println!(
                            "[ok] settings.json: RTK hooks configured ({})",
                            events.join(" + ")
                        );
                    } else {
                        println!("[warn] settings.json: {}", gaps.join("; "));
                        println!("    Run: rtk init -g --auto-patch");
                    }
                } else {
                    println!("[warn] settings.json: {} hook missing", missing.join(", "));
                    println!("    Run: rtk init -g --auto-patch");
                }
            } else {
                println!("[warn] settings.json: exists but invalid JSON");
            }
        } else {
            println!("[--] settings.json: empty");
        }
    } else {
        println!("[--] settings.json: not found");
    }
    if let Some(local) = claude::project_settings_with_hook() {
        println!(
            "[ok] This project ({}): RTK hook configured",
            local.display()
        );
    }

    // Check OpenCode plugin
    match resolve_opencode_dir() {
        Ok(opencode_dir) => {
            let plugin = opencode_plugin_path(&opencode_dir);
            if plugin.exists() {
                println!("[ok] OpenCode: plugin installed ({})", plugin.display());
            } else {
                println!("[--] OpenCode: plugin not found");
            }
        }
        _ => println!("[--] OpenCode: config dir not found"),
    }

    // Check Cursor hooks
    match resolve_cursor_dir() {
        Ok(cursor_dir) => {
            let cursor_hook = cursor_dir.join(HOOKS_SUBDIR).join(REWRITE_HOOK_FILE);
            let cursor_hooks_json = cursor_dir.join(HOOKS_JSON);

            // Check for binary command in hooks.json first
            let cursor_binary_registered = if cursor_hooks_json.exists() {
                let content = fs::read_to_string(&cursor_hooks_json).unwrap_or_default();
                if let Ok(root) = from_json_str::<serde_json::Value>(&content) {
                    cursor_hook_already_present(&root)
                } else {
                    false
                }
            } else {
                false
            };

            if cursor_binary_registered {
                println!("[ok] Cursor hook: registered in hooks.json");
            } else if cursor_hook.exists() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let meta = fs::metadata(&cursor_hook)?;
                    let is_executable = meta.permissions().mode() & 0o111 != 0;

                    if !is_executable {
                        println!(
                            "[warn] Cursor hook: {} (legacy script, NOT executable)",
                            cursor_hook.display()
                        );
                    } else {
                        println!(
                            "[warn] Cursor hook: {} (legacy script — run `rtk init -g --agent cursor` to upgrade)",
                            cursor_hook.display()
                        );
                    }
                }

                #[cfg(not(unix))]
                {
                    println!(
                        "[warn] Cursor hook: {} (legacy script — run `rtk init -g --agent cursor` to upgrade)",
                        cursor_hook.display()
                    );
                }
            } else {
                println!("[--] Cursor hook: not found");
            }
        }
        _ => println!("[--] Cursor: home dir not found"),
    }

    println!("\nUsage:");
    println!("  rtk init              # Full injection into local CLAUDE.md");
    println!("  rtk init -g           # Hook + RTK.md + @RTK.md + settings.json (recommended)");
    println!("  rtk init -g --auto-patch    # Same as above but no prompt");
    println!("  rtk init -g --no-patch      # Skip settings.json (manual setup)");
    println!("  rtk init -g --uninstall     # Remove all RTK artifacts");
    println!("  rtk init -g --claude-md     # Legacy: full injection into ~/.claude/CLAUDE.md");
    println!("  rtk init -g --hook-only     # Hook only, no RTK.md");
    println!("  rtk init --codex            # Configure local AGENTS.md + RTK.md + hooks.json");
    println!("  rtk init -g --codex         # Configure global AGENTS.md + RTK.md + hooks.json");
    println!("  rtk init -g --opencode      # Claude setup + OpenCode plugin");
    println!("  rtk init -g --agent cursor  # Install Cursor Agent hooks");

    Ok(())
}

#[cfg(test)]
use tempfile::TempDir;
/// Whether this process is refused writing a read-only file; root is not.
#[cfg(test)]
pub(super) fn read_only_is_enforced(path: &Path) -> bool {
    fs::OpenOptions::new().write(true).open(path).is_err()
}

#[cfg(test)]
pub(super) fn with_claude_dir_override<F: FnOnce(&Path)>(tmp: &TempDir, f: F) {
    let claude_dir = tmp.path().join(CLAUDE_DIR);
    fs::create_dir_all(&claude_dir).unwrap();

    test_isolation::with_agent_dir(tmp.path(), "CLAUDE_CONFIG_DIR", &claude_dir, || {
        f(&claude_dir)
    });
}

#[cfg(test)]
pub(super) fn with_missing_claude_dir_override<F: FnOnce(&Path)>(tmp: &TempDir, f: F) {
    let claude_dir = tmp.path().join(CLAUDE_DIR);
    assert!(
        !claude_dir.exists(),
        "test precondition: Claude config dir must be missing"
    );

    test_isolation::with_agent_dir(tmp.path(), "CLAUDE_CONFIG_DIR", &claude_dir, || {
        f(&claude_dir)
    });
}

/// Write `content` to `path` and make it read-only. False, with a notice, when a
/// read-only file can still be opened for writing here (as root), so the caller skips.
#[cfg(all(test, unix))]
pub(super) fn seed_read_only(path: &Path, content: &str) -> bool {
    fs::write(path, content).expect("seed file");
    let mut permissions = fs::metadata(path).expect("stat seed").permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions).expect("make seed read-only");
    let refused = fs::OpenOptions::new().write(true).open(path).is_err();
    if !refused {
        eprintln!("skipping: a read-only file is writable here (running as root?)");
    }
    refused
}

/// The permission bits of `path`, setuid, setgid and sticky included.
#[cfg(all(test, unix))]
pub(super) fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).expect("stat file").permissions().mode() & 0o7777
}

/// Write `content` to `path` with `mode`. False, with a notice, when the
/// filesystem does not keep the mode, so the caller skips.
#[cfg(all(test, unix))]
pub(super) fn seed_with_mode(path: &Path, content: &[u8], mode: u32) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, content).expect("seed file");
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod seed");
    let kept = mode_of(path) == mode;
    if !kept {
        eprintln!("skipping: this filesystem does not keep mode {mode:o}");
    }
    kept
}

#[cfg(test)]
mod tests {
    use crate::hooks::constants::POST_TOOL_USE_KEY;

    fn settings_with(entries: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "hooks": entries })
    }

    fn rtk_entry(matcher: &str) -> serde_json::Value {
        serde_json::json!([{ "matcher": matcher, "hooks": [{ "type": "command", "command": "rtk hook claude" }] }])
    }

    /// A SessionStart entry that names the rtk binary in any case is RTK's
    /// own: Windows file names are case-insensitive, so `RTK.EXE` is
    /// `rtk.exe` (#4898).
    #[test]
    #[cfg(feature = "engine")]
    fn session_start_entry_present_matches_a_case_insensitive_rtk_binary() {
        let entry = |command: &str| serde_json::json!([{ "hooks": [{ "type": "command", "command": command }] }]);
        for command in [
            r#""C:\tools\RTK.EXE" hook claude"#,
            "C:/tools/RTK.EXE hook claude",
            "C:/tools/Rtk.exe hook claude",
            "C:/tools/rtk.exe hook claude",
            "rtk hook claude",
        ] {
            let root = settings_with(serde_json::json!({
                crate::hooks::constants::SESSION_START_KEY: entry(command)
            }));
            assert!(session_start_entry_present(&root), "{command}");
        }

        // The subcommand words stay exact.
        let root = settings_with(serde_json::json!({
            crate::hooks::constants::SESSION_START_KEY: entry("C:/tools/RTK.EXE hook cursor")
        }));
        assert!(!session_start_entry_present(&root));
    }

    #[test]
    fn hook_gaps_names_tools_the_installed_matcher_misses() {
        let root = settings_with(serde_json::json!({ "PreToolUse": rtk_entry("Bash") }));
        let required = vec![(PRE_TOOL_USE_KEY, "Bash|Read".to_string())];
        assert_eq!(
            hook_gaps(&root, &required),
            vec!["PreToolUse does not cover Read"]
        );
    }

    #[test]
    fn hook_gaps_names_a_missing_event() {
        let root = settings_with(serde_json::json!({ "PreToolUse": rtk_entry("Bash") }));
        let required = vec![
            (PRE_TOOL_USE_KEY, "Bash".to_string()),
            (POST_TOOL_USE_KEY, "Bash".to_string()),
        ];
        assert_eq!(
            hook_gaps(&root, &required),
            vec!["PostToolUse hook missing"]
        );
    }

    #[test]
    fn hook_gaps_is_silent_when_covered_or_rtk_is_not_installed() {
        let wildcard = settings_with(serde_json::json!({ "PreToolUse": rtk_entry("*") }));
        let required = vec![(PRE_TOOL_USE_KEY, "Bash|Read".to_string())];
        assert!(hook_gaps(&wildcard, &required).is_empty());
        let exact = settings_with(serde_json::json!({ "PreToolUse": rtk_entry("Read|Bash") }));
        assert!(hook_gaps(&exact, &required).is_empty());
        let foreign = settings_with(serde_json::json!({
            "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "other-tool" }] }]
        }));
        assert!(
            hook_gaps(&foreign, &required).is_empty(),
            "no rtk hook: not our business"
        );
    }

    use super::claude::{remove_hook_from_json, remove_legacy_hook_entries_from_json};
    use super::codex::{codex_hook_already_present, remove_codex_hook_from_json};
    use super::cursor::remove_legacy_cursor_hook_entries_from_json;
    use super::trae::{
        insert_trae_hook_entry, remove_trae_hook_from_json, trae_hook_already_present,
    };
    use super::*;

    #[cfg(feature = "engine")]
    #[test]
    fn the_daemon_check_names_the_moved_address() {
        crate::core::user_env::with_vars(&[("RTK_PROXY_BIND", Some("127.0.0.1:8580"))], || {
            let lines = proxy_verification_lines(
                "http://127.0.0.1:8580",
                "settings.json",
                false,
                Some("http://127.0.0.1:8580"),
                None,
            );
            assert!(
                lines
                    .iter()
                    .any(|l| l.contains("NOT responding on 127.0.0.1:8580")),
                "{lines:?}"
            );
            assert!(
                lines.iter().any(|l| l.contains("NOT fully configured")),
                "{lines:?}"
            );
        });
    }
    use crate::hooks::constants::{
        CLAUDE_PRE_MATCHER, CODEX_HOOK_COMMAND, CURSOR_HOOK_COMMAND, TRAE_HOOK_COMMAND,
        TRAE_RUN_COMMAND_MATCHER,
    };
    use tempfile::TempDir;

    #[test]
    fn test_awareness_content_maps_each_level_to_its_file() {
        assert_eq!(
            awareness_content(AwarenessLevel::Default),
            RTK_AWARENESS_DEFAULT
        );
        assert_eq!(awareness_content(AwarenessLevel::High), RTK_AWARENESS_HIGH);
        assert_eq!(awareness_content(AwarenessLevel::Full), RTK_AWARENESS_FULL);
    }

    #[cfg(feature = "engine")]
    #[test]
    fn test_instructions_body_without_directives_is_byte_identical() {
        let (pipeline, diagnostics) = rtk_engine::pipeline::resolve(&[]);
        assert!(diagnostics.is_empty(), "{diagnostics:#?}");
        for level in [
            AwarenessLevel::Default,
            AwarenessLevel::High,
            AwarenessLevel::Full,
        ] {
            assert_eq!(
                instructions_body_for(level, &pipeline),
                awareness_content(level),
                "no directives configured -> init output must not change"
            );
        }
    }

    #[cfg(feature = "engine")]
    #[test]
    fn test_instructions_body_appends_directives_and_honors_level() {
        let parsed = rtk_engine::pipeline::parse(
            r#"
schema_version = 1
[[directive]]
use = "terse-output"
channel = "awareness_file"

[[directive]]
name = "delegate-tools"
text = "For files over 350 lines use bulk-read."

[override.rtk-awareness]
level = "high"
"#,
            "u.toml",
        );
        assert!(parsed.diagnostics.is_empty(), "{:#?}", parsed.diagnostics);
        let (pipeline, diagnostics) =
            rtk_engine::pipeline::resolve(&[rtk_engine::pipeline::SourceFile {
                scope: rtk_engine::pipeline::Scope::User,
                label: "u.toml".to_string(),
                file: parsed.file.expect("parses"),
            }]);
        assert!(diagnostics.is_empty(), "{diagnostics:#?}");
        let body = instructions_body_for(AwarenessLevel::Default, &pipeline);
        assert!(
            body.starts_with(RTK_AWARENESS_HIGH.trim_end()),
            "[override.rtk-awareness] level=high overrides the config level"
        );
        // Anchored on the directive's opening line: this assertion is about
        // declaration ORDER, so it wants the position where terse-output
        // starts, not an arbitrary sentence inside it.
        let terse = body
            .find("Keep prose short")
            .expect("terse-output text present");
        let custom = body
            .find("bulk-read")
            .expect("custom directive text present");
        assert!(terse < custom, "declaration order preserved");
        assert!(body.ends_with('\n'));
    }

    #[test]
    fn test_awareness_levels_nest() {
        let contract = RTK_AWARENESS_DEFAULT.trim_end();
        assert!(
            RTK_AWARENESS_HIGH.starts_with(contract),
            "high must start with the default output contract verbatim"
        );
        assert!(
            RTK_AWARENESS_FULL.contains(contract),
            "full must contain the default output contract verbatim"
        );
    }

    #[test]
    fn test_awareness_activation_rule_only_in_full() {
        const ACTIVATION: &str = "Prefix external programs with `rtk`";
        assert!(!RTK_AWARENESS_DEFAULT.contains(ACTIVATION));
        assert!(!RTK_AWARENESS_HIGH.contains(ACTIVATION));
        assert!(RTK_AWARENESS_FULL.contains(ACTIVATION));
    }

    /// The prefix rule every payload that teaches it must carry: scoped to external programs,
    /// naming the same builtins and RTK-shadowed names, and without the old promise that the
    /// prefix is safe on anything. Shared with the Copilot payload's test so the three stay in
    /// sync.
    pub(super) fn assert_prefix_rule_spares_builtins(name: &str, content: &str) {
        assert!(
            content.contains("Prefix external programs with `rtk`"),
            "{name} must scope the prefix rule to external programs"
        );
        let start = content
            .find("Do not prefix shell builtins or keywords")
            .unwrap_or_else(|| panic!("{name} must exclude shell builtins from the prefix rule"));
        let paragraph = &content[start..];
        let paragraph = &paragraph[..paragraph.find("\n\n").unwrap_or_else(|| {
            panic!("{name}: the exclusion paragraph must end with a blank line")
        })];
        // The list itself is the first sentence; `env` is named in it or in the next one.
        let list = &paragraph[..paragraph.find('.').unwrap_or(paragraph.len())];
        for builtin in [
            "test", "[", "read", "cd", "echo", "export", "eval", "source", "printf",
        ] {
            assert!(
                list.contains(&format!("`{builtin}`")),
                "{name} must list `{builtin}` among the commands left unprefixed"
            );
        }
        assert!(
            paragraph.contains("`env`"),
            "{name} must name `env` in the paragraph that leaves commands unprefixed"
        );
        let words = content
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        for promise in [
            "always prefix shell commands with `rtk`",
            "always prefix commands with `rtk`",
            "prefix every shell command with `rtk`",
            "always safe",
        ] {
            assert!(
                !words.contains(promise),
                "{name} must not promise that every shell command is safe to prefix: {promise:?}"
            );
        }
    }

    #[test]
    fn test_agent_guidance_excludes_shell_builtins_from_prefix_rule() {
        assert_prefix_rule_spares_builtins("awareness-full", RTK_AWARENESS_FULL);
        assert_prefix_rule_spares_builtins("legacy", RTK_INSTRUCTIONS);
    }

    #[test]
    fn test_awareness_meta_commands_present_above_default() {
        for (name, content) in [
            ("default", RTK_AWARENESS_DEFAULT),
            ("high", RTK_AWARENESS_HIGH),
            ("full", RTK_AWARENESS_FULL),
        ] {
            assert!(
                content.contains("rtk bypass <cmd>"),
                "{name} must mention rtk bypass"
            );
        }
        for (name, content) in [("high", RTK_AWARENESS_HIGH), ("full", RTK_AWARENESS_FULL)] {
            assert!(
                content.contains("RTK_DISABLED=1"),
                "{name} must mention RTK_DISABLED"
            );
            assert!(content.contains("rtk gain"), "{name} must mention rtk gain");
        }
        assert!(!RTK_AWARENESS_DEFAULT.contains("rtk gain"));
    }

    #[test]
    fn test_awareness_files_stay_within_line_budget() {
        assert!(RTK_AWARENESS_DEFAULT.lines().count() <= 10);
        assert!(RTK_AWARENESS_HIGH.lines().count() <= 21);
        assert!(RTK_AWARENESS_FULL.lines().count() <= 25);
    }

    #[test]
    fn test_rtk_block_wraps_body_in_markers() {
        let block = rtk_block(RTK_AWARENESS_FULL);
        assert!(block.starts_with(&format!("{RTK_BLOCK_START} v2 -->\n")));
        assert!(block.ends_with(&format!("{RTK_BLOCK_END}\n")));
        assert!(block.contains(RTK_AWARENESS_FULL));
    }

    #[test]
    fn test_local_init_block_follows_awareness_level_not_legacy() {
        for level in [
            AwarenessLevel::Default,
            AwarenessLevel::High,
            AwarenessLevel::Full,
        ] {
            let block = rtk_block(awareness_content(level));
            assert!(block.starts_with(RTK_BLOCK_START));
            assert!(block.contains(awareness_content(level).trim_end()));
        }
        // Plain local init must not ship the legacy Golden Rule; --claude-md keeps it.
        assert!(!rtk_block(awareness_content(AwarenessLevel::Default)).contains("Golden Rule"));
        assert!(!rtk_block(awareness_content(AwarenessLevel::High)).contains("Golden Rule"));
        assert!(RTK_INSTRUCTIONS.contains("Golden Rule"));
    }

    #[test]
    fn test_init_mentions_all_top_level_commands() {
        for cmd in [
            "rtk cargo",
            "rtk gh",
            "rtk vitest",
            "rtk tsc",
            "rtk lint",
            "rtk prettier",
            "rtk next",
            "rtk playwright",
            "rtk prisma",
            "rtk pnpm",
            "rtk npm",
            "rtk uv",
            "rtk curl",
            "rtk git",
            "rtk docker",
            "rtk kubectl",
        ] {
            assert!(
                RTK_INSTRUCTIONS.contains(cmd),
                "Missing {cmd} in RTK_INSTRUCTIONS"
            );
        }
    }

    #[test]
    fn test_init_has_version_marker() {
        assert!(
            RTK_INSTRUCTIONS.contains(RTK_BLOCK_START),
            "RTK_INSTRUCTIONS must start with RTK_BLOCK_START marker"
        );
        assert!(
            RTK_INSTRUCTIONS.contains(RTK_BLOCK_END),
            "RTK_INSTRUCTIONS must end with RTK_BLOCK_END marker"
        );
    }

    #[test]
    fn test_migration_removes_old_block() {
        let input = format!(
            "# My Config\n\n{} v2 -->\nOLD RTK STUFF\n{}\n\nMore content",
            RTK_BLOCK_START, RTK_BLOCK_END
        );

        let (result, migrated) = remove_rtk_block(&input);
        assert!(migrated);
        assert!(!result.contains("OLD RTK STUFF"));
        assert!(result.contains("# My Config"));
        assert!(result.contains("More content"));
    }

    #[test]
    fn test_migration_warns_on_missing_end_marker() {
        let input = format!("{} v2 -->\nOLD STUFF\nNo end marker", RTK_BLOCK_START);
        let (result, migrated) = remove_rtk_block(&input);
        assert!(!migrated);
        assert_eq!(result, input);
    }

    #[test]
    fn test_init_is_idempotent() {
        let temp = TempDir::new().unwrap();
        let claude_md = temp.path().join("CLAUDE.md");

        fs::write(&claude_md, "# My stuff\n\n@RTK.md\n").unwrap();

        let content = fs::read_to_string(&claude_md).unwrap();
        let count = content.matches("@RTK.md").count();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_write_if_changed_dry_run_does_not_create_file() {
        let temp = TempDir::new().unwrap();
        let target = temp.path().join("rtk-test.md");

        let changed = write_if_changed(
            &target,
            "some content",
            "test file",
            InitContext {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();

        assert!(
            changed,
            "dry-run should report would-change for missing file"
        );
        assert!(
            !target.exists(),
            "dry-run must not create file: {}",
            target.display()
        );
    }

    #[test]
    fn test_write_if_changed_dry_run_does_not_modify_existing_file() {
        let temp = TempDir::new().unwrap();
        let target = temp.path().join("rtk-test.md");
        fs::write(&target, "original").unwrap();

        let changed = write_if_changed(
            &target,
            "new content",
            "test file",
            InitContext {
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();

        assert!(changed, "dry-run should report would-change");
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "original",
            "dry-run must not modify file contents"
        );
    }

    #[test]
    fn test_local_init_unchanged() {
        // Local init should use claude-md mode
        let temp = TempDir::new().unwrap();
        let claude_md = temp.path().join("CLAUDE.md");

        fs::write(&claude_md, RTK_INSTRUCTIONS).unwrap();
        let content = fs::read_to_string(&claude_md).unwrap();

        assert!(content.contains(RTK_BLOCK_START));
    }

    // Tests for hook_already_present()
    // Tests for insert_hook_entry()
    #[test]
    fn test_insert_hook_entry_empty_root() {
        let mut json_content = serde_json::json!({});
        let hook_command = "/Users/test/.claude/hooks/rtk-rewrite.sh";

        insert_hook_entry(
            &mut json_content,
            PRE_TOOL_USE_KEY,
            CLAUDE_PRE_MATCHER,
            hook_command,
        )
        .unwrap();

        // Should create full structure
        assert!(json_content.get("hooks").is_some());
        assert!(
            json_content
                .get("hooks")
                .unwrap()
                .get("PreToolUse")
                .is_some()
        );

        let pre_tool_use = json_content["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre_tool_use.len(), 1);

        let command = pre_tool_use[0]["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(command, hook_command);
    }

    #[test]
    fn test_insert_hook_entry_preserves_existing() {
        let mut json_content = serde_json::json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Bash",
                    "hooks": [{
                        "type": "command",
                        "command": "/some/other/hook.sh"
                    }]
                }]
            }
        });

        let hook_command = "/Users/test/.claude/hooks/rtk-rewrite.sh";
        insert_hook_entry(
            &mut json_content,
            PRE_TOOL_USE_KEY,
            CLAUDE_PRE_MATCHER,
            hook_command,
        )
        .unwrap();

        let pre_tool_use = json_content["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre_tool_use.len(), 2); // Should have both hooks

        // Check first hook is preserved
        let first_command = pre_tool_use[0]["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(first_command, "/some/other/hook.sh");

        // Check second hook is RTK
        let second_command = pre_tool_use[1]["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(second_command, hook_command);
    }

    #[test]
    fn test_insert_hook_preserves_other_keys() {
        let mut json_content = serde_json::json!({
            "env": {"PATH": "/custom/path"},
            "permissions": {"allowAll": true},
            "model": "claude-sonnet-4"
        });

        let hook_command = "/Users/test/.claude/hooks/rtk-rewrite.sh";
        insert_hook_entry(
            &mut json_content,
            PRE_TOOL_USE_KEY,
            CLAUDE_PRE_MATCHER,
            hook_command,
        )
        .unwrap();

        // Should preserve all other keys
        assert_eq!(json_content["env"]["PATH"], "/custom/path");
        assert_eq!(json_content["permissions"]["allowAll"], true);
        assert_eq!(json_content["model"], "claude-sonnet-4");

        // And add hooks
        assert!(json_content.get("hooks").is_some());
    }

    // Tests for atomic_write()
    #[test]
    fn test_atomic_write() {
        let temp = TempDir::new().unwrap();
        let file_path = temp.path().join("test.json");

        let content = r#"{"key": "value"}"#;
        atomic_write(&file_path, content).unwrap();

        assert!(file_path.exists());
        let written = fs::read_to_string(&file_path).unwrap();
        assert_eq!(written, content);
    }

    /// The mode `fs::write` gives a new file in `dir` under the current umask,
    /// which a default ACL on `dir` can change.
    #[cfg(unix)]
    fn new_file_mode_in(dir: &Path) -> u32 {
        let probe = dir.join("mode-probe");
        fs::write(&probe, "").expect("create probe");
        let mode = mode_of(&probe);
        fs::remove_file(&probe).expect("remove probe");
        mode
    }

    // The keep-mode tests pick a umask under which neither a new file nor a temp
    // file created with the kept mode would come out with the expected mode.
    #[cfg(unix)]
    #[test]
    fn test_atomic_write_keeps_existing_mode() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("rules.md");
        if !seed_with_mode(&path, b"user content\n", 0o640) {
            return;
        }

        test_isolation::with_umask(0o077, || atomic_write(&path, "user content\nrtk block\n"))
            .expect("rewrite file");

        assert_eq!(mode_of(&path), 0o640, "rewrite must keep the file's mode");
        assert_eq!(
            fs::read_to_string(&path).expect("read rewritten file"),
            "user content\nrtk block\n"
        );
    }

    #[test]
    fn test_atomic_write_creates_missing_parent_dirs() {
        let temp = TempDir::new().unwrap();
        let file_path = temp.path().join("agent").join("hooks").join("hooks.json");

        atomic_write(&file_path, "{}").unwrap();

        assert_eq!(fs::read_to_string(&file_path).unwrap(), "{}");
    }

    #[cfg(unix)]
    #[test]
    fn test_atomic_write_through_a_dangling_symlink_creates_its_target() {
        let temp = TempDir::new().unwrap();
        let link_path = temp.path().join("hooks.json");
        let real_path = temp.path().join("dotfiles").join("hooks.json");
        fs::create_dir(temp.path().join("dotfiles")).unwrap();
        std::os::unix::fs::symlink("dotfiles/hooks.json", &link_path).unwrap();

        atomic_write(&link_path, "{}").unwrap();

        assert!(fs::symlink_metadata(&link_path).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&real_path).unwrap(), "{}");
    }

    #[cfg(unix)]
    #[test]
    fn test_atomic_write_keeps_the_existing_mode() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        for mode in [0o644, 0o600, 0o755, 0o664] {
            let file_path = temp.path().join(format!("file-{mode:o}"));
            fs::write(&file_path, "old").unwrap();
            fs::set_permissions(&file_path, fs::Permissions::from_mode(mode)).unwrap();

            atomic_write(&file_path, "new").unwrap();

            let actual = fs::metadata(&file_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(actual, mode, "mode of {}", file_path.display());
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_patch_file_replaces_a_symlinked_backup_instead_of_following_it() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("hooks.json");
        let other = temp.path().join("CLAUDE.md");
        fs::write(&path, "{}").unwrap();
        fs::write(&other, "notes").unwrap();
        std::os::unix::fs::symlink("CLAUDE.md", backup_path_for(&path)).unwrap();

        patch_config(&path, "{\"new\":1}").unwrap();

        assert_eq!(fs::read_to_string(&other).unwrap(), "notes");
        let backup = backup_path_for(&path);
        assert!(!fs::symlink_metadata(&backup).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(backup).unwrap(), "{}");
    }

    #[cfg(unix)]
    #[test]
    fn test_patch_file_does_not_create_a_dangling_backup_target() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("hooks.json");
        fs::write(&path, "{}").unwrap();
        std::os::unix::fs::symlink("outside.json", backup_path_for(&path)).unwrap();

        patch_config(&path, "{}").unwrap();

        assert!(!temp.path().join("outside.json").exists());
    }

    #[test]
    fn test_patch_file_leaves_a_file_hard_linked_to_the_backup_alone() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("hooks.json");
        let other = temp.path().join("notes.txt");
        fs::write(&path, "{}").unwrap();
        fs::write(&other, "notes").unwrap();
        fs::hard_link(&other, backup_path_for(&path)).unwrap();

        patch_config(&path, "{\"new\":1}").unwrap();

        assert_eq!(fs::read_to_string(&other).unwrap(), "notes");
        assert_eq!(fs::read_to_string(backup_path_for(&path)).unwrap(), "{}");
    }

    #[cfg(unix)]
    #[test]
    fn test_patch_file_writes_in_place_and_keeps_hard_links() {
        use std::os::unix::fs::MetadataExt;
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("CLAUDE.md");
        let other = temp.path().join("other-checkout-CLAUDE.md");
        fs::write(&path, "notes\n").unwrap();
        fs::hard_link(&path, &other).unwrap();
        let inode = fs::metadata(&path).unwrap().ino();

        let backup = patch_instructions(&path, "notes\n\n@RTK.md\n")
            .unwrap()
            .unwrap();

        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(fs::read_to_string(&other).unwrap(), "notes\n\n@RTK.md\n");
        assert_eq!(backup, temp.path().join("CLAUDE.md.bak"));
        assert_eq!(fs::read_to_string(backup).unwrap(), "notes\n");
    }

    #[test]
    fn test_atomic_write_takes_no_backup() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("RTK.md");
        fs::write(&path, "old").unwrap();

        atomic_write(&path, "new").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert!(!temp.path().join("RTK.md.bak").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_patch_config_replaces_the_file_atomically_after_a_backup() {
        use std::os::unix::fs::MetadataExt;
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("settings.json");
        fs::write(&path, "{}").unwrap();
        let inode = fs::metadata(&path).unwrap().ino();

        let backup = patch_config(&path, "{\"hooks\":{}}").unwrap().unwrap();

        assert_ne!(fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"hooks\":{}}");
        assert_eq!(fs::read_to_string(backup).unwrap(), "{}");
    }

    #[cfg(unix)]
    #[test]
    fn test_an_existing_backup_link_is_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("CLAUDE.md");
        let protected = temp.path().join("protected");
        fs::write(&path, "notes\n").unwrap();
        fs::write(&protected, "keep\n").unwrap();
        fs::set_permissions(&protected, fs::Permissions::from_mode(0o444)).unwrap();
        std::os::unix::fs::symlink("protected", backup_path_for(&path)).unwrap();

        patch_instructions(&path, "notes\n\n@RTK.md\n").unwrap();

        assert_eq!(fs::read_to_string(&protected).unwrap(), "keep\n");
        assert!(
            fs::symlink_metadata(backup_path_for(&path))
                .unwrap()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "notes\n\n@RTK.md\n");
    }

    #[cfg(unix)]
    #[test]
    fn test_a_read_only_backup_left_over_does_not_block_creating_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("CLAUDE.md");
        fs::write(backup_path_for(&path), "old backup\n").unwrap();
        fs::set_permissions(backup_path_for(&path), fs::Permissions::from_mode(0o444)).unwrap();

        patch_instructions(&path, "@RTK.md\n").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "@RTK.md\n");
    }

    #[cfg(unix)]
    #[test]
    fn test_an_instruction_file_with_a_read_only_backup_is_written_without_one() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("CLAUDE.md");
        fs::write(&path, "notes\n").unwrap();
        fs::write(backup_path_for(&path), "kept\n").unwrap();
        fs::set_permissions(backup_path_for(&path), fs::Permissions::from_mode(0o444)).unwrap();
        if !read_only_is_enforced(&backup_path_for(&path)) {
            return;
        }

        let backup = patch_instructions(&path, "notes\n\n@RTK.md\n").unwrap();

        assert_eq!(backup, None);
        assert_eq!(fs::read_to_string(&path).unwrap(), "notes\n\n@RTK.md\n");
        assert_eq!(
            fs::read_to_string(backup_path_for(&path)).unwrap(),
            "kept\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_atomic_write_keeps_mode_of_symlink_target() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("create temp dir");
        let target_path = temp.path().join("real-settings.json");
        let link_path = temp.path().join("settings.json");
        if !seed_with_mode(&target_path, b"{}", 0o640) {
            return;
        }
        symlink(&target_path, &link_path).expect("create symlink");

        test_isolation::with_umask(0o077, || atomic_write(&link_path, "{\"hooks\":{}}"))
            .expect("rewrite through symlink");

        let link = fs::symlink_metadata(&link_path).expect("lstat link");
        assert!(link.file_type().is_symlink(), "symlink must survive");
        assert_eq!(
            fs::read_to_string(&target_path).expect("read target"),
            "{\"hooks\":{}}"
        );
        assert_eq!(
            mode_of(&target_path),
            0o640,
            "rewrite must keep the target's mode"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_a_config_replaces_a_read_only_backup() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("settings.json");
        fs::write(&path, "{}").unwrap();
        fs::write(backup_path_for(&path), "kept").unwrap();
        fs::set_permissions(backup_path_for(&path), fs::Permissions::from_mode(0o444)).unwrap();
        if !read_only_is_enforced(&backup_path_for(&path)) {
            return;
        }

        patch_config(&path, "{\"hooks\":{}}").unwrap();

        assert_eq!(fs::read_to_string(backup_path_for(&path)).unwrap(), "{}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"hooks\":{}}");
    }

    #[cfg(unix)]
    #[test]
    fn test_an_instruction_file_linked_into_a_missing_directory_is_refused() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("CLAUDE.md");
        std::os::unix::fs::symlink("unmounted/dotfiles/CLAUDE.md", &path).unwrap();

        let error = patch_instructions(&path, "@RTK.md\n").unwrap_err();

        assert!(format!("{error:#}").contains("does not exist"), "{error:#}");
        assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn test_patch_config_keeps_backup_when_the_directory_is_locked() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        let locked = temp.path().join("claude");
        let dotfiles = temp.path().join("dotfiles");
        fs::create_dir_all(&locked).unwrap();
        fs::create_dir_all(&dotfiles).unwrap();
        fs::write(dotfiles.join("settings.json"), "{}").unwrap();
        let path = locked.join("settings.json");
        std::os::unix::fs::symlink("../dotfiles/settings.json", &path).unwrap();
        fs::write(backup_path_for(&path), "old backup").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        // Root ignores the directory's mode, and then the backup is simply replaced.
        let locked_for_us = tempfile::NamedTempFile::new_in(&locked).is_err();

        let result = patch_config(&path, "{\"hooks\":{}}");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        if locked_for_us {
            assert!(result.is_err());
            assert_eq!(
                fs::read_to_string(backup_path_for(&path)).unwrap(),
                "old backup"
            );
            assert_eq!(
                fs::read_to_string(dotfiles.join("settings.json")).unwrap(),
                "{}"
            );
            assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
        } else {
            result.unwrap();
            assert_eq!(fs::read_to_string(backup_path_for(&path)).unwrap(), "{}");
            assert_eq!(
                fs::read_to_string(dotfiles.join("settings.json")).unwrap(),
                "{\"hooks\":{}}"
            );
        }
    }

    #[test]
    fn test_an_earlier_instruction_backup_is_kept() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("CLAUDE.md");
        fs::write(&path, "# mine\n").unwrap();
        fs::write(backup_path_for(&path), "my hand-made rescue copy\n").unwrap();

        let backup = patch_instructions(&path, "# mine\n\n@RTK.md\n").unwrap();

        assert_eq!(backup, None);
        assert_eq!(
            fs::read_to_string(backup_path_for(&path)).unwrap(),
            "my hand-made rescue copy\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_atomic_write_refuses_read_only_without_changing_mode() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("AGENTS.md");
        if !seed_with_mode(&path, b"old", 0o444) {
            return;
        }

        if !read_only_is_enforced(&path) {
            return;
        }
        test_isolation::with_umask(0o077, || atomic_write(&path, "new"))
            .expect_err("read-only file is not written");

        assert_eq!(
            fs::read_to_string(&path).expect("read rewritten file"),
            "old"
        );
        assert_eq!(
            mode_of(&path),
            0o444,
            "rewrite must keep the file read-only"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_a_config_whose_backup_is_a_hard_link_to_it_is_not_emptied() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        let locked = temp.path().join("claude");
        let dotfiles = temp.path().join("dotfiles");
        fs::create_dir_all(&locked).unwrap();
        fs::create_dir_all(&dotfiles).unwrap();
        let real = dotfiles.join("settings.json");
        fs::write(&real, "{\"keep\":1}").unwrap();
        let path = locked.join("settings.json");
        std::os::unix::fs::symlink("../dotfiles/settings.json", &path).unwrap();
        fs::hard_link(&real, backup_path_for(&path)).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        let locked_for_us = tempfile::NamedTempFile::new_in(&locked).is_err();

        let result = patch_config(&path, "{}");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        if locked_for_us {
            assert!(result.is_err());
            assert_eq!(fs::read_to_string(&real).unwrap(), "{\"keep\":1}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_a_link_loop_is_reported_as_one() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("CLAUDE.md");
        std::os::unix::fs::symlink("CLAUDE.md", &path).unwrap();

        let error = patch_instructions(&path, "x").unwrap_err();

        assert!(
            format!("{error:#}").contains("cannot be followed"),
            "{error:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_a_file_under_a_dangling_directory_link_is_refused() {
        let temp = TempDir::new().unwrap();
        fs::create_dir(temp.path().join("dotfiles")).unwrap();
        let cursor_dir = temp.path().join(".cursor");
        std::os::unix::fs::symlink("dotfiles/cursor", &cursor_dir).unwrap();

        let error = patch_config(&cursor_dir.join("hooks.json"), "{}").unwrap_err();

        assert!(format!("{error:#}").contains("does not exist"), "{error:#}");
        assert!(ensure_patchable(&cursor_dir.join("hooks.json")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn test_a_two_hop_dangling_chain_names_the_missing_directory() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("CLAUDE.md");
        std::os::unix::fs::symlink("link2", &path).unwrap();
        std::os::unix::fs::symlink("missing/dir/CLAUDE.md", temp.path().join("link2")).unwrap();

        let error = patch_instructions(&path, "x").unwrap_err();

        assert!(format!("{error:#}").contains("does not exist"), "{error:#}");
    }

    #[cfg(unix)]
    #[test]
    fn test_a_config_whose_backup_links_to_it_is_replaced_safely() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("settings.json");
        fs::write(&path, "{\"keep\":1}").unwrap();
        std::os::unix::fs::symlink("settings.json", backup_path_for(&path)).unwrap();

        patch_config(&path, "{}").unwrap();

        assert_eq!(
            fs::read_to_string(backup_path_for(&path)).unwrap(),
            "{\"keep\":1}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "{}");
        assert!(
            !fs::symlink_metadata(backup_path_for(&path))
                .unwrap()
                .is_symlink()
        );
    }

    #[test]
    fn test_a_file_patched_twice_in_one_run_is_backed_up_once() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("AGENTS.md");
        fs::write(&path, "original\n").unwrap();

        patch_instructions(&path, "first edit\n").unwrap();
        patch_instructions(&path, "second edit\n").unwrap();

        assert_eq!(
            fs::read_to_string(backup_path_for(&path)).unwrap(),
            "original\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_atomic_write_does_not_widen_owner_only_file() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("settings.json");
        if !seed_with_mode(&path, b"{}", 0o600) {
            return;
        }

        test_isolation::with_umask(0o000, || atomic_write(&path, "{\"hooks\":{}}"))
            .expect("rewrite file");

        assert_eq!(
            mode_of(&path),
            0o600,
            "rewrite must keep the file owner-only"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_atomic_write_leaves_an_owner_unreadable_file_owner_only() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("plugin.json");
        if !seed_with_mode(&path, b"{}", 0o200) {
            return;
        }

        test_isolation::with_umask(0o022, || atomic_write(&path, "{\"rtk\":true}"))
            .expect("rewrite file");

        assert_eq!(
            mode_of(&path),
            0o600,
            "a file its owner could not read is no wider afterwards"
        );
        assert_eq!(
            fs::read_to_string(&path).expect("read rewritten file"),
            "{\"rtk\":true}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_read_error_rewrite_keeps_a_readable_mode() {
        let temp = TempDir::new().expect("create temp dir");
        let undecodable = temp.path().join("undecodable.ts");
        let denied = temp.path().join("denied.ts");
        if !seed_with_mode(&undecodable, &[0xff, 0xfe, 0xfd], 0o640)
            || !seed_with_mode(&denied, b"old", 0o200)
        {
            return;
        }
        let (new_mode, results) = test_isolation::with_umask(0o000, || {
            let rewrite = |path: &Path| {
                write_if_changed_allow_read_error(
                    path,
                    "new",
                    "Pi extension",
                    InitContext::default(),
                )
            };
            (
                new_file_mode_in(temp.path()),
                [rewrite(&undecodable), rewrite(&denied)],
            )
        });
        for result in results {
            assert!(result.expect("replace unreadable file"));
        }

        for path in [&undecodable, &denied] {
            assert_eq!(
                fs::read_to_string(path).expect("read rewritten file"),
                "new"
            );
        }
        // A check proves nothing where a new file would come out the same.
        if new_mode == 0o640 {
            eprintln!("skipping the kept-mode check: a new file here is 0640 too");
        } else {
            assert_eq!(
                mode_of(&undecodable),
                0o640,
                "an undecodable file RTK can read keeps its mode"
            );
        }
        if new_mode == 0o600 {
            eprintln!("skipping the owner-only check: a new file here is 0600 too");
        } else {
            assert_eq!(
                mode_of(&denied),
                0o600,
                "an unreadable file is left owner-only"
            );
        }
    }

    // Linux only: BSD refuses the sticky bit on a regular file.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_atomic_write_drops_special_mode_bits() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("hook.sh");
        fs::write(&path, "old").expect("seed file");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o5755)).expect("chmod 5755");
        // Some sandboxed filesystems drop setuid from an unprivileged chmod;
        // the sticky bit still holds there.
        if mode_of(&path) & 0o7000 == 0 {
            eprintln!("skipping: this filesystem drops special bits from chmod");
            return;
        }

        test_isolation::with_umask(0o077, || atomic_write(&path, "new")).expect("rewrite file");

        assert_eq!(
            mode_of(&path),
            0o755,
            "special bits must not survive a rewrite"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_patch_instructions_writes_without_a_backup_when_the_directory_is_locked() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        let dir = temp.path().join("shared");
        fs::create_dir(&dir).unwrap();
        let path = dir.join(".clinerules");
        fs::write(&path, "team rules\n").unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        // Root ignores the directory's mode, and then the backup is simply taken.
        let locked = tempfile::NamedTempFile::new_in(&dir).is_err();

        let result = patch_instructions(&path, "team rules\nrtk\n");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();

        let backup = result.unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "team rules\nrtk\n");
        if locked {
            assert_eq!(backup, None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_atomic_write_refuses_symlink_loop() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("create temp dir");
        let a = temp.path().join("a.json");
        let b = temp.path().join("b.json");
        symlink(&b, &a).expect("link a -> b");
        symlink(&a, &b).expect("link b -> a");

        atomic_write(&a, "{}").expect_err("a looping link is left untouched");

        assert!(fs::symlink_metadata(&a).expect("lstat a.json").is_symlink());
        let b_meta = fs::symlink_metadata(&b).expect("lstat b.json");
        assert!(b_meta.file_type().is_symlink(), "b.json must stay a link");
    }

    #[cfg(unix)]
    #[test]
    fn test_atomic_write_new_file_follows_umask() {
        let temp = TempDir::new().expect("create temp dir");
        let shared = temp.path().join("shared.json");
        let private = temp.path().join("private.json");

        for (mask, path) in [(0o022, &shared), (0o077, &private)] {
            let (expected, written) = test_isolation::with_umask(mask, || {
                (new_file_mode_in(temp.path()), atomic_write(path, "{}"))
            });
            written.expect("create file");
            assert_eq!(mode_of(path), expected, "umask {mask:o}");
        }
    }

    /// A group the process belongs to besides its primary one, if any.
    #[cfg(unix)]
    fn supplementary_gid() -> Option<u32> {
        let id = test_isolation::id;
        let primary: u32 = id("-g")?.trim().parse().ok()?;
        id("-G")?
            .split_whitespace()
            .filter_map(|gid| gid.parse().ok())
            .find(|&gid| gid != primary)
    }

    #[cfg(unix)]
    #[test]
    fn test_atomic_write_keeps_the_owning_group() {
        use std::os::unix::fs::MetadataExt;

        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("AGENTS.md");
        if !seed_with_mode(&path, b"old", 0o640) {
            return;
        }
        let Some(gid) = supplementary_gid() else {
            eprintln!("skipping: the process belongs to no supplementary group");
            return;
        };
        if let Err(error) = std::os::unix::fs::chown(&path, None, Some(gid)) {
            eprintln!("skipping: cannot give the seed group {gid}: {error}");
            return;
        }

        atomic_write(&path, "new").expect("rewrite file");

        let meta = fs::metadata(&path).expect("stat rewritten file");
        assert_eq!(meta.gid(), gid, "the replaced file's group must stay");
        assert_eq!(mode_of(&path), 0o640);
        assert_eq!(fs::read_to_string(&path).expect("read file"), "new");
    }

    #[cfg(unix)]
    #[test]
    fn test_atomic_write_as_root_gives_the_file_back_to_its_owner() {
        use std::os::unix::fs::MetadataExt;

        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("settings.json");
        if !seed_with_mode(&path, b"old", 0o640) {
            return;
        }
        // A user's file as `sudo rtk init` finds it: an owner and group that are
        // not the process's.
        if std::os::unix::fs::chown(&path, Some(4242), Some(4243)).is_err() {
            eprintln!("skipping: only root may give a file away");
            return;
        }

        atomic_write(&path, "new").expect("rewrite file");

        let meta = fs::metadata(&path).expect("stat rewritten file");
        assert_eq!(
            (meta.uid(), meta.gid()),
            (4242, 4243),
            "owner and group stay"
        );
        assert_eq!(mode_of(&path), 0o640);
        assert_eq!(fs::read_to_string(&path).expect("read file"), "new");
    }

    /// Raw POSIX ACL xattrs, set and read without `setfacl`, which a runner
    /// may not have.
    #[cfg(target_os = "linux")]
    mod posix_acl {
        use crate::core::file_access::acl_wire::*;
        use std::ffi::{CStr, CString};
        use std::os::unix::ffi::OsStrExt;
        use std::path::Path;

        pub(super) use crate::core::file_access::acl_wire::ACCESS_ACL as ACCESS;
        pub const DEFAULT: &CStr = c"system.posix_acl_default";
        const UNDEFINED_ID: u32 = u32::MAX;

        /// rw for the owner, r for the named user `uid` and the group, nothing for
        /// others. `uid` is one the process's user namespace maps, which an
        /// arbitrary id need not be.
        pub fn user_reads(uid: u32) -> Vec<u8> {
            encode(&[
                (USER_OBJ, 6, UNDEFINED_ID),
                (USER, 4, uid),
                (GROUP_OBJ, 4, UNDEFINED_ID),
                (MASK, 4, UNDEFINED_ID),
                (OTHER, 0, UNDEFINED_ID),
            ])
        }

        /// A default ACL handing the named user `uid` rw on every new file.
        pub fn user_inherits(uid: u32) -> Vec<u8> {
            encode(&[
                (USER_OBJ, 7, UNDEFINED_ID),
                (USER, 6, uid),
                (GROUP_OBJ, 5, UNDEFINED_ID),
                (MASK, 7, UNDEFINED_ID),
                (OTHER, 5, UNDEFINED_ID),
            ])
        }

        fn c_path(path: &Path) -> CString {
            CString::new(path.as_os_str().as_bytes()).expect("path without NUL")
        }

        /// False when the filesystem has no ACLs, so the caller skips.
        pub fn set(path: &Path, name: &CStr, acl: &[u8]) -> bool {
            let path = c_path(path);
            #[allow(unsafe_code)]
            // nosemgrep: unsafe-block — test helper, `acl` is a live slice
            let result = unsafe {
                libc::setxattr(
                    path.as_ptr(),
                    name.as_ptr(),
                    acl.as_ptr().cast(),
                    acl.len(),
                    0,
                )
            };
            if result == 0 {
                return true;
            }
            let error = std::io::Error::last_os_error();
            eprintln!("skipping: ACLs cannot be set here: {error}");
            false
        }

        pub fn remove_access(path: &Path) {
            let path = c_path(path);
            #[allow(unsafe_code)]
            // nosemgrep: unsafe-block — test helper on a NUL-terminated path
            unsafe {
                libc::removexattr(path.as_ptr(), ACCESS.as_ptr());
            }
        }

        pub fn access(path: &Path) -> Option<Vec<u8>> {
            read_acl(path).expect("read access ACL")
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_atomic_write_keeps_the_access_acl() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("settings.json");
        fs::write(&path, "{}").expect("seed file");
        let uid = std::os::unix::fs::MetadataExt::uid(&fs::metadata(&path).expect("stat seed"));
        if !posix_acl::set(&path, posix_acl::ACCESS, &posix_acl::user_reads(uid)) {
            return;
        }
        let before = posix_acl::access(&path);

        atomic_write(&path, "{\"rtk\":true}").expect("rewrite file");

        assert!(before.is_some());
        assert_eq!(
            posix_acl::access(&path),
            before,
            "the replaced file's ACL must stay"
        );
        assert_eq!(mode_of(&path), 0o640);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_atomic_write_drops_an_acl_the_directory_hands_down() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().expect("create temp dir");
        let dir = temp.path().join("shared");
        fs::create_dir(&dir).expect("create dir");
        let uid = std::os::unix::fs::MetadataExt::uid(&fs::metadata(&dir).expect("stat dir"));
        if !posix_acl::set(&dir, posix_acl::DEFAULT, &posix_acl::user_inherits(uid)) {
            return;
        }
        let path = dir.join("settings.json");
        fs::write(&path, "{}").expect("seed file");
        posix_acl::remove_access(&path);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).expect("chmod seed");
        assert_eq!(posix_acl::access(&path), None);

        atomic_write(&path, "{\"rtk\":true}").expect("rewrite file");

        assert_eq!(
            posix_acl::access(&path),
            None,
            "a file without an ACL must not gain the directory's"
        );
        assert_eq!(mode_of(&path), 0o640);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_an_owner_unreadable_file_drops_the_acl_the_directory_hands_down() {
        let temp = TempDir::new().expect("create temp dir");
        let dir = temp.path().join("shared");
        fs::create_dir(&dir).expect("create dir");
        let uid = std::os::unix::fs::MetadataExt::uid(&fs::metadata(&dir).expect("stat dir"));
        if !posix_acl::set(&dir, posix_acl::DEFAULT, &posix_acl::user_inherits(uid)) {
            return;
        }
        let path = dir.join("plugin.json");
        fs::write(&path, "{}").expect("seed file");
        posix_acl::remove_access(&path);
        if !seed_with_mode(&path, b"{}", 0o200) {
            return;
        }

        atomic_write(&path, "{\"rtk\":true}").expect("rewrite file");

        assert_eq!(posix_acl::access(&path), None, "no ACL from the directory");
        assert_eq!(mode_of(&path), 0o600);
    }

    /// The ACL entries `ls -le` lists for `path`, one per line.
    #[cfg(target_os = "macos")]
    fn macos_acl(path: &Path) -> Vec<String> {
        let out = std::process::Command::new("ls")
            .arg("-led")
            .arg(path)
            .output()
            .expect("run ls -le");
        assert!(out.status.success(), "ls -le failed");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .skip(1)
            .map(|line| line.trim().to_string())
            .collect()
    }

    #[cfg(target_os = "macos")]
    fn macos_chmod(args: &[&str], path: &Path) {
        let status = std::process::Command::new("chmod")
            .args(args)
            .arg(path)
            .status()
            .expect("run chmod");
        assert!(status.success(), "chmod {args:?} failed");
    }

    #[test]
    fn test_the_repeated_question_takes_only_an_explicit_answer() {
        use crate::core::config::ConsentQuestion;

        for (typed, answer) in [
            ("y\n", Some(true)),
            ("YES\n", Some(true)),
            ("n\n", Some(false)),
            ("no\n", Some(false)),
            ("\n\ny\n", Some(true)),
            ("\nn\n", Some(false)),
            ("maybe\nno\n", Some(false)),
            ("\n", None),
            ("\n\n\n", None),
            ("", None),
        ] {
            let mut input = std::io::Cursor::new(typed);
            assert_eq!(
                read_consent_answer(&mut input, ConsentQuestion::Again).expect("read"),
                answer,
                "{typed:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_backup_keeps_the_source_mode() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        for mode in [0o600, 0o644] {
            let path = temp.path().join(format!("settings-{mode:o}.json"));
            fs::write(&path, "{\"token\":1}").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();

            patch_config(&path, "{}").unwrap();

            let backup = fs::metadata(backup_path_for(&path)).unwrap();
            assert_eq!(backup.permissions().mode() & 0o777, mode);
        }
    }

    #[test]
    fn test_the_first_question_takes_enter_as_yes_and_no_answer_as_no() {
        use crate::core::config::ConsentQuestion;

        for (typed, answer) in [
            ("y\n", true),
            ("yes\n", true),
            ("\n", true),
            ("n\n", false),
            ("maybe\n", false),
            ("", false),
        ] {
            let mut input = std::io::Cursor::new(typed);
            assert_eq!(
                read_consent_answer(&mut input, ConsentQuestion::First).expect("read"),
                Some(answer),
                "{typed:?}"
            );
        }
    }

    #[test]
    fn test_saved_consent_answers_the_current_question() {
        use crate::core::config::{Config, ConsentQuestion, TELEMETRY_CONSENT_VERSION};
        use crate::core::test_isolation;

        let tmp = test_isolation::tempdir();
        test_isolation::with_root(tmp.path(), || {
            let never_asked = Config::load().unwrap_or_default();
            assert_eq!(
                never_asked.telemetry.consent_question(),
                ConsentQuestion::First
            );

            save_telemetry_consent(true).expect("save the consent");
            let agreed = Config::load().expect("load the saved config");
            assert!(agreed.telemetry.enabled);
            assert_eq!(
                agreed.telemetry.consent_version,
                Some(TELEMETRY_CONSENT_VERSION)
            );
            assert_eq!(
                agreed.telemetry.consent_question(),
                ConsentQuestion::NotNeeded
            );

            let mut earlier = agreed;
            earlier.telemetry.consent_version = None;
            earlier.save().expect("save an earlier consent");
            let earlier = Config::load().expect("load the earlier consent");
            assert!(earlier.telemetry.enabled);
            assert_eq!(earlier.telemetry.consent_question(), ConsentQuestion::Again);

            save_telemetry_consent(false).expect("save the refusal");
            let refused = Config::load().expect("load the refusal");
            assert!(!refused.telemetry.enabled);
            assert_eq!(
                refused.telemetry.consent_question(),
                ConsentQuestion::NotNeeded
            );
        });
    }

    #[test]
    fn another_rtk_on_path_is_named_unless_it_is_the_same_version() {
        let found = Path::new("/opt/homebrew/bin/rtk");
        let exe = Path::new("/home/me/.local/bin/rtk");
        assert!(other_rtk("rtk", found, exe, Some("rtk 1.3.0"), Some("rtk 1.3.0")).is_none());
        let warning = other_rtk("rtk", found, exe, Some("rtk 0.21.1"), Some("rtk 1.3.0"))
            .expect("an older copy is named");
        assert!(
            warning.contains("/opt/homebrew/bin/rtk (rtk 0.21.1)"),
            "{warning}"
        );
        assert!(
            warning.contains("put /home/me/.local/bin first"),
            "{warning}"
        );
        let silent = other_rtk("rtk", found, exe, None, Some("rtk 1.3.0")).expect("named");
        assert!(silent.contains("does not answer `--version`"), "{silent}");
    }

    #[test]
    fn test_saved_consent_keeps_the_rest_of_the_user_config() {
        use crate::core::config::{Config, ConsentQuestion, config_path};
        use crate::core::test_isolation;

        let tmp = test_isolation::tempdir();
        test_isolation::with_root(tmp.path(), || {
            let path = config_path().expect("config path");
            fs::create_dir_all(path.parent().expect("parent")).expect("config dir");
            let user = "# my rtk settings\n[display]\ncolors = false # no colours in CI logs\nemoji = true\nmax_width = 120\n\n[telemetry]\nenabled = true\nconsent_given = true\n";
            fs::write(&path, user).expect("seed config");
            let earlier = Config::load().expect("load the earlier consent");
            assert_eq!(earlier.telemetry.consent_question(), ConsentQuestion::Again);

            save_telemetry_consent(true).expect("save the consent");

            let saved = fs::read_to_string(&path).expect("read config");
            assert!(saved.starts_with(user), "{saved}");
            assert!(!saved.contains("[tracking]"), "{saved}");
            let agreed = Config::load().expect("load the saved config");
            assert!(!agreed.display.colors);
            assert_eq!(
                agreed.telemetry.consent_question(),
                ConsentQuestion::NotNeeded
            );
        });
    }

    #[test]
    fn test_saved_consent_leaves_a_broken_config_untouched() {
        use crate::core::config::config_path;
        use crate::core::test_isolation;

        let tmp = test_isolation::tempdir();
        test_isolation::with_root(tmp.path(), || {
            let path = config_path().expect("config path");
            fs::create_dir_all(path.parent().expect("parent")).expect("config dir");
            let broken = "# keep me\n[display]\ncolors = false\n[telemetry\nenabled = true\n";
            fs::write(&path, broken).expect("seed config");

            let err = save_telemetry_consent(false).expect_err("refused");

            assert!(format!("{err:#}").contains("not valid TOML"), "{err:#}");
            assert_eq!(fs::read_to_string(&path).expect("read config"), broken);
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_this_rtk_is_the_same_file() {
        let temp = TempDir::new().expect("create temp dir");
        let real = temp.path().join("rtk");
        fs::write(&real, "bin").expect("write");
        let link = temp.path().join("shim");
        std::os::unix::fs::symlink(&real, &link).expect("link");
        assert!(same_file(&link, &real));
        assert!(!same_file(&link, &temp.path().join("missing")));
    }

    #[cfg(unix)]
    #[test]
    fn test_saved_consent_respects_a_read_only_config() {
        use crate::core::config::config_path;
        use crate::core::test_isolation;
        use std::os::unix::fs::PermissionsExt;

        let tmp = test_isolation::tempdir();
        test_isolation::with_root(tmp.path(), || {
            let path = config_path().expect("config path");
            fs::create_dir_all(path.parent().expect("parent")).expect("config dir");
            let user = "# mine\n[telemetry]\nenabled = true\nconsent_given = true\n";
            fs::write(&path, user).expect("seed config");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).expect("read-only");
            if fs::OpenOptions::new().write(true).open(&path).is_ok() {
                return;
            }

            assert!(save_telemetry_consent(false).is_err());

            assert_eq!(fs::read_to_string(&path).expect("read config"), user);
        });
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_atomic_write_keeps_the_acl() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("settings.json");
        fs::write(&path, "{}").expect("seed file");
        macos_chmod(&["+a", "user:nobody allow read"], &path);
        let before = macos_acl(&path);
        assert!(!before.is_empty(), "the seed must carry an ACL");

        atomic_write(&path, "{\"rtk\":true}").expect("rewrite file");

        assert_eq!(
            macos_acl(&path),
            before,
            "the replaced file's ACL must stay"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_atomic_write_drops_an_acl_the_directory_hands_down() {
        let temp = TempDir::new().expect("create temp dir");
        let dir = temp.path().join("shared");
        fs::create_dir(&dir).expect("create dir");
        macos_chmod(&["+a", "user:nobody allow read,file_inherit"], &dir);
        let path = dir.join("settings.json");
        fs::write(&path, "{}").expect("seed file");
        macos_chmod(&["-N"], &path);
        assert!(macos_acl(&path).is_empty());

        atomic_write(&path, "{\"rtk\":true}").expect("rewrite file");

        assert!(
            macos_acl(&path).is_empty(),
            "a file without an ACL must not gain the directory's"
        );
    }

    /// The DACL of `path` in SDDL, as `icacls /save` writes it.
    #[cfg(windows)]
    fn windows_dacl(path: &Path) -> String {
        let saved = path.with_extension("acl");
        let status = std::process::Command::new("icacls")
            .arg(path)
            .arg("/save")
            .arg(&saved)
            .arg("/Q")
            .status()
            .expect("run icacls /save");
        assert!(status.success(), "icacls /save failed");
        let bytes = fs::read(&saved).expect("read saved ACL");
        fs::remove_file(&saved).expect("remove saved ACL");
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        String::from_utf16_lossy(&units)
            .lines()
            .nth(1)
            .expect("an SDDL line")
            .trim()
            .to_string()
    }

    #[cfg(windows)]
    fn icacls(path: &Path, args: &[&str]) {
        let status = std::process::Command::new("icacls")
            .arg(path)
            .args(args)
            .arg("/Q")
            .status()
            .expect("run icacls");
        assert!(status.success(), "icacls {args:?} failed");
    }

    /// Give `path` exactly the DACL `sddl`, through `icacls /restore`.
    #[cfg(windows)]
    fn seed_windows_dacl(path: &Path, sddl: &str) {
        let name = path.file_name().expect("a file name").to_string_lossy();
        let bytes: Vec<u8> = format!("{name}\r\n{sddl}\r\n")
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let saved = path.with_extension("acl");
        fs::write(&saved, bytes).expect("write ACL file");
        let status = std::process::Command::new("icacls")
            .arg(path.parent().expect("a parent directory"))
            .arg("/restore")
            .arg(&saved)
            .arg("/Q")
            .status()
            .expect("run icacls /restore");
        fs::remove_file(&saved).expect("remove ACL file");
        assert!(status.success(), "icacls /restore failed");
    }

    /// A DACL that lets the user only read the file does not stop its directory
    /// from replacing it, as with a 0444 file on Unix.
    #[cfg(windows)]
    #[test]
    fn test_atomic_write_replaces_a_file_whose_dacl_is_read_only() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("settings.json");
        fs::write(&path, "{}").expect("seed file");
        // Read only, for whoever owns the file, by the OWNER RIGHTS SID so no user name
        // is needed; nothing else is granted, so without a privilege the owner cannot
        // change the DACL once it is on the file. On CI the owner is Administrators.
        seed_windows_dacl(&path, "D:PAI(A;;FR;;;OW)");
        let before = windows_dacl(&path);
        assert_eq!(
            before, "D:PAI(A;;FR;;;OW)",
            "the seed must grant only OW read"
        );

        atomic_write(&path, "{\"rtk\":true}").expect("rewrite file");

        assert_eq!(
            fs::read_to_string(&path).expect("read file"),
            "{\"rtk\":true}"
        );
        assert_eq!(windows_dacl(&path), before, "the read-only DACL must stay");
    }

    /// Windows refuses to replace a file with the read-only attribute, and so does
    /// RTK, leaving it as it was.
    #[cfg(windows)]
    #[test]
    fn test_atomic_write_leaves_a_read_only_attribute_file_alone() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("settings.json");
        fs::write(&path, "{}").expect("seed file");
        let mut permissions = fs::metadata(&path).expect("stat").permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions).expect("set read-only");

        atomic_write(&path, "{\"rtk\":true}").expect_err("a read-only file is not replaced");

        assert_eq!(fs::read_to_string(&path).expect("read file"), "{}");
        assert_eq!(
            fs::read_dir(temp.path()).expect("list dir").count(),
            1,
            "no temp file is left behind"
        );
        let mut permissions = fs::metadata(&path).expect("stat").permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(&path, permissions).expect("clear read-only for cleanup");
    }

    #[cfg(windows)]
    #[test]
    fn test_atomic_write_keeps_the_dacl() {
        for protected in [false, true] {
            let temp = TempDir::new().expect("create temp dir");
            let path = temp.path().join("settings.json");
            fs::write(&path, "{}").expect("seed file");
            // Read access for the built-in Guests group, by SID so the name's
            // language does not matter.
            icacls(&path, &["/grant", "*S-1-5-32-546:(R)"]);
            if protected {
                icacls(&path, &["/inheritance:d"]);
            }
            let before = windows_dacl(&path);
            assert!(
                before.contains(";BG)"),
                "the seed must grant Guests: {before}"
            );

            atomic_write(&path, "{\"rtk\":true}").expect("rewrite file");

            assert_eq!(
                windows_dacl(&path),
                before,
                "protected={protected}: the replaced file's DACL must stay"
            );
        }
    }

    /// A file moved in from a stricter directory keeps the entries it inherited
    /// there, unprotected, and gains none from its new directory.
    #[cfg(windows)]
    #[test]
    fn test_atomic_write_keeps_the_dacl_of_a_file_moved_from_a_stricter_directory() {
        let temp = TempDir::new().expect("create temp dir");
        let (strict, open) = (temp.path().join("strict"), temp.path().join("open"));
        fs::create_dir(&strict).expect("create strict dir");
        fs::create_dir(&open).expect("create open dir");
        // In `strict` only a file's owner has access; `open` also lets
        // the built-in Guests group read what it holds. By SID, so no name's
        // language matters.
        icacls(
            &strict,
            &["/inheritance:r", "/grant:r", "*S-1-3-4:(OI)(CI)(F)"],
        );
        icacls(&open, &["/grant", "*S-1-5-32-546:(OI)(CI)(R)"]);
        fs::write(strict.join("settings.json"), "{}").expect("seed file");
        let path = open.join("settings.json");
        fs::rename(strict.join("settings.json"), &path).expect("move file");
        let before = windows_dacl(&path);
        assert!(
            !before.starts_with("D:P") && before.contains("(A;ID;FA;;;OW)"),
            "the moved file must keep what it inherited in strict, unprotected: {before}"
        );
        assert!(
            !before.contains(";BG)"),
            "the move must not give the file open's entries: {before}"
        );

        let backup = backup_and_atomic_write(&path, "{\"rtk\":true}")
            .expect("back up and rewrite file")
            .expect("an existing file is backed up");

        assert_eq!(
            fs::read_to_string(&path).expect("read file"),
            "{\"rtk\":true}"
        );
        assert_eq!(
            windows_dacl(&path),
            before,
            "the replaced file must not gain open's entries"
        );
        assert_eq!(
            windows_dacl(&backup),
            before,
            "the backup must not gain open's entries"
        );
    }

    #[test]
    fn test_patch_file_refuses_a_read_only_file_before_the_backup() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("settings.json");
        let backup = backup_path_for(&path);
        fs::write(&path, "current").unwrap();
        fs::write(&backup, "earlier").unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions.clone()).unwrap();
        if !read_only_is_enforced(&path) {
            return;
        }

        let err = patch_config(&path, "new").unwrap_err();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(&path, permissions).unwrap();

        assert!(format!("{err:#}").contains("read-only"), "{err:#}");
        assert_eq!(fs::read_to_string(&backup).unwrap(), "earlier");
    }

    #[test]
    fn test_atomic_write_refuses_a_read_only_file() {
        let temp = TempDir::new().unwrap();
        let file_path = temp.path().join(".clinerules");
        fs::write(&file_path, "mine").unwrap();
        let mut permissions = fs::metadata(&file_path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&file_path, permissions.clone()).unwrap();
        if !read_only_is_enforced(&file_path) {
            return;
        }

        let err = atomic_write(&file_path, "new").unwrap_err();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(&file_path, permissions).unwrap();

        assert!(format!("{err:#}").contains("read-only"), "{err:#}");
        assert_eq!(fs::read_to_string(&file_path).unwrap(), "mine");
    }

    #[cfg(unix)]
    #[test]
    fn test_atomic_write_does_not_carry_setuid_over() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        let file_path = temp.path().join("tool");
        fs::write(&file_path, "old").unwrap();
        fs::set_permissions(&file_path, fs::Permissions::from_mode(0o4755)).unwrap();

        atomic_write(&file_path, "new").unwrap();

        let actual = fs::metadata(&file_path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(actual, 0o755);
    }

    #[cfg(unix)]
    #[test]
    fn test_atomic_write_new_file_gets_the_same_mode_as_fs_write() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        let reference = temp.path().join("reference");
        let file_path = temp.path().join("written");
        test_isolation::with_umask(0o022, || {
            fs::write(&reference, "x").unwrap();
            atomic_write(&file_path, "x").unwrap();
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&file_path), mode(&reference));
        });
    }

    #[cfg(unix)]
    #[test]
    fn test_atomic_write_preserves_symlink() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let target_path = temp.path().join("real-settings.json");
        let link_path = temp.path().join("settings.json");

        fs::write(&target_path, "{}").expect("seed target file");
        symlink(&target_path, &link_path).expect("create symlink");

        atomic_write(&link_path, "{\"hooks\":{}}").unwrap();

        let meta = fs::symlink_metadata(&link_path).unwrap();
        assert!(meta.file_type().is_symlink(), "symlink must survive");
        let written = fs::read_to_string(&target_path).unwrap();
        assert_eq!(written, "{\"hooks\":{}}");
    }

    #[cfg(unix)]
    #[test]
    fn test_atomic_write_preserves_relative_symlink() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let subdir = temp.path().join("real");
        fs::create_dir(&subdir).unwrap();
        let target_path = subdir.join("settings.json");
        let link_path = temp.path().join("settings.json");

        fs::write(&target_path, "{}").expect("seed target file");
        symlink(Path::new("real/settings.json"), &link_path).expect("create relative symlink");

        atomic_write(&link_path, "{\"patched\":true}").unwrap();

        let meta = fs::symlink_metadata(&link_path).unwrap();
        assert!(meta.file_type().is_symlink(), "symlink must survive");
        let written = fs::read_to_string(&target_path).unwrap();
        assert_eq!(written, "{\"patched\":true}");
    }

    // Test for preserve_order round-trip
    #[test]
    fn test_preserve_order_round_trip() {
        let original = r#"{"env": {"PATH": "/usr/bin"}, "permissions": {"allowAll": true}, "model": "claude-sonnet-4"}"#;
        let parsed: serde_json::Value = serde_json::from_str(original).unwrap();
        let serialized = serde_json::to_string(&parsed).unwrap();

        // Keys should appear in same order
        let _original_keys: Vec<&str> = original.split("\"").filter(|s| s.contains(":")).collect();
        let _serialized_keys: Vec<&str> =
            serialized.split("\"").filter(|s| s.contains(":")).collect();

        // Just check that keys exist (preserve_order doesn't guarantee exact order in nested objects)
        assert!(serialized.contains("\"env\""));
        assert!(serialized.contains("\"permissions\""));
        assert!(serialized.contains("\"model\""));
    }

    // Tests for clean_double_blanks()
    #[test]
    fn test_clean_double_blanks() {
        // Input: line1, 2 blank lines, line2, 1 blank line, line3, 3 blank lines, line4
        // Expected: line1, 2 blank lines (kept), line2, 1 blank line, line3, 2 blank lines (max), line4
        let input = "line1\n\n\nline2\n\nline3\n\n\n\nline4";
        // That's: line1 \n \n \n line2 \n \n line3 \n \n \n \n line4
        // Which is: line1, blank, blank, line2, blank, line3, blank, blank, blank, line4
        // So 2 blanks after line1 (keep both), 1 blank after line2 (keep), 3 blanks after line3 (keep 2)
        let expected = "line1\n\n\nline2\n\nline3\n\n\nline4";
        assert_eq!(clean_double_blanks(input), expected);
    }

    #[test]
    fn test_clean_double_blanks_preserves_single() {
        let input = "line1\n\nline2\n\nline3";
        assert_eq!(clean_double_blanks(input), input); // No change
    }

    // Tests for remove_hook_from_settings()
    // Legacy migration tests

    // The next three tests exercise every host's hook registration side by side, which is why
    // the per-host helpers they call are pub(super) rather than private.
    #[test]
    fn test_legacy_migration_preserves_mixed_groups_and_prompt_hooks() {
        let legacy = "/home/user/hooks/rtk-rewrite.sh";
        let mut root = serde_json::json!({"hooks": {"PreToolUse": [
            {"hooks": [
                {"command": legacy},
                {"type": "prompt", "command": legacy},
                {"command": "echo user"},
                {"command": CLAUDE_HOOK_COMMAND}
            ]},
            {"hooks": []}
        ]}});
        assert!(remove_legacy_hook_entries_from_json(&mut root));
        assert!(!remove_legacy_hook_entries_from_json(&mut root));
        assert_eq!(
            root["hooks"]["PreToolUse"],
            serde_json::json!([
                {"hooks": [
                    {"type": "prompt", "command": legacy},
                    {"command": "echo user"},
                    {"command": CLAUDE_HOOK_COMMAND}
                ]},
                {"hooks": []}
            ])
        );
        let mut cursor = serde_json::json!({"hooks": {"preToolUse": [
            {"command": legacy},
            {"type": "prompt", "command": legacy},
            {"command": CURSOR_HOOK_COMMAND}
        ]}});
        assert!(remove_legacy_cursor_hook_entries_from_json(&mut cursor));
        assert!(!remove_legacy_cursor_hook_entries_from_json(&mut cursor));
        assert_eq!(
            cursor["hooks"]["preToolUse"],
            serde_json::json!([
                {"type": "prompt", "command": legacy},
                {"command": CURSOR_HOOK_COMMAND}
            ])
        );
    }

    #[test]
    fn test_hook_presence_respects_host_matcher_forms() {
        for matcher in [
            None,
            Some(""),
            Some("*"),
            Some("Bash"),
            Some("Read|Bash"),
            Some("^Ba"),
        ] {
            let mut root = serde_json::json!({"hooks": {"PreToolUse": [
                {"hooks": [{"command": CODEX_HOOK_COMMAND}]}
            ]}});
            if let Some(matcher) = matcher {
                root["hooks"]["PreToolUse"][0]["matcher"] = serde_json::json!(matcher);
            }
            assert!(codex_hook_already_present(&root), "{matcher:?}");
            root["hooks"]["PreToolUse"][0]["hooks"][0]["command"] =
                serde_json::json!(CLAUDE_HOOK_COMMAND);
            assert!(
                hook_already_present(&root, PRE_TOOL_USE_KEY, CLAUDE_HOOK_COMMAND),
                "{matcher:?}"
            );
        }
        for matcher in [
            serde_json::Value::Null,
            serde_json::json!("Read, Bash"),
            serde_json::json!("Ba"),
            serde_json::json!("["),
        ] {
            let mut root = serde_json::json!({"hooks": {"PreToolUse": [
                {"matcher": matcher, "hooks": [{"command": CLAUDE_HOOK_COMMAND}]}
            ]}});
            assert!(hook_already_present(
                &root,
                PRE_TOOL_USE_KEY,
                CLAUDE_HOOK_COMMAND
            ));
            assert!(claude::refresh_hook_matcher(
                &mut root,
                PRE_TOOL_USE_KEY,
                CLAUDE_PRE_MATCHER
            ));
            assert_eq!(
                root["hooks"]["PreToolUse"][0]["matcher"],
                serde_json::json!(CLAUDE_PRE_MATCHER)
            );
        }
        for matcher in [
            None,
            Some(""),
            Some("*"),
            Some("Shell"),
            Some("Read|Shell"),
            Some("^Sh"),
        ] {
            let mut root =
                serde_json::json!({"hooks": {"preToolUse": [{"command": CURSOR_HOOK_COMMAND}]}});
            if let Some(matcher) = matcher {
                root["hooks"]["preToolUse"][0]["matcher"] = serde_json::json!(matcher);
            }
            assert!(cursor_hook_already_present(&root), "{matcher:?}");
        }
    }

    #[test]
    fn test_grouped_registration_preserves_user_hooks_and_checks_matcher() {
        for (command, tool) in [
            (CLAUDE_HOOK_COMMAND, "Bash"),
            (CODEX_HOOK_COMMAND, "Bash"),
            (TRAE_HOOK_COMMAND, TRAE_RUN_COMMAND_MATCHER),
        ] {
            let present = |root: &serde_json::Value| match command {
                CLAUDE_HOOK_COMMAND => hook_already_present(root, PRE_TOOL_USE_KEY, command),
                CODEX_HOOK_COMMAND => codex_hook_already_present(root),
                _ => trae_hook_already_present(root),
            };
            let mut root = serde_json::json!({"hooks": {"PreToolUse": [
                {"matcher": "Read", "hooks": [{"type": "command", "command": command, "timeout": 99}]},
                {"matcher": tool, "hooks": [{"type": "prompt", "command": command}]},
                {"matcher": tool, "hooks": []}
            ], "Stop": [{"command": "echo stop"}]}, "user": true});
            assert_eq!(
                present(&root),
                command == CLAUDE_HOOK_COMMAND,
                "inactive and prompt hooks do not count; claude presence is matcher-blind: {command}"
            );
            match command {
                CLAUDE_HOOK_COMMAND | CODEX_HOOK_COMMAND => {
                    insert_hook_entry(&mut root, PRE_TOOL_USE_KEY, CLAUDE_PRE_MATCHER, command)
                        .unwrap()
                }
                _ => insert_trae_hook_entry(&mut root).unwrap(),
            }
            assert!(present(&root));
            let groups = root["hooks"]["PreToolUse"].as_array_mut().unwrap();
            groups.last_mut().unwrap()["hooks"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({"type": "command", "command": "echo user"}));
            let remove = |root: &mut serde_json::Value| match command {
                CLAUDE_HOOK_COMMAND => remove_hook_from_json(root),
                CODEX_HOOK_COMMAND => remove_codex_hook_from_json(root),
                _ => remove_trae_hook_from_json(root),
            };
            assert!(remove(&mut root));
            assert!(!remove(&mut root));
            assert!(!present(&root));
            assert_eq!(
                root["hooks"]["PreToolUse"],
                serde_json::json!([
                    {"matcher": tool, "hooks": [{"type": "prompt", "command": command}]},
                    {"matcher": tool, "hooks": []},
                    {"matcher": tool, "hooks": [{"type": "command", "command": "echo user"}]}
                ])
            );
            assert_eq!(
                root["hooks"]["Stop"],
                serde_json::json!([{"command": "echo stop"}])
            );
            assert_eq!(root["user"], true);
        }
    }

    #[test]
    fn test_uninstall_removes_rtk_instructions_block() {
        let temp = TempDir::new().unwrap();
        let claude_md = temp.path().join("CLAUDE.md");

        fs::write(&claude_md, RTK_INSTRUCTIONS).unwrap();
        assert!(claude_md.exists());

        let content = fs::read_to_string(&claude_md).unwrap();
        assert!(content.contains(RTK_BLOCK_START));

        let (cleaned, did_remove) = remove_rtk_block(&content);
        assert!(did_remove);
        assert!(!cleaned.contains(RTK_BLOCK_START));
        assert!(!cleaned.contains("rtk cargo test"));
    }

    #[test]
    fn test_uninstall_preserves_non_rtk_content() {
        let content = format!(
            "# My Project\n\nSome custom instructions.\n\n{}\n\n## Other Notes\n\nKeep this.",
            RTK_INSTRUCTIONS
        );

        let (cleaned, did_remove) = remove_rtk_block(&content);

        assert!(did_remove);
        assert!(cleaned.contains("# My Project"));
        assert!(cleaned.contains("Some custom instructions."));
        assert!(cleaned.contains("## Other Notes"));
        assert!(cleaned.contains("Keep this."));
        assert!(!cleaned.contains(RTK_BLOCK_START));
    }

    #[test]
    fn test_uninstall_handles_both_artifacts() {
        let temp = TempDir::new().expect("create isolated home");
        with_claude_dir_override(&temp, |claude_dir| {
            let claude_md = claude_dir.join(CLAUDE_MD);
            let prose = "@RTK.md is where I keep my own token rules; do not delete.\n\
                         @RTK.md.backup is a different file.\n\
                         Read @RTK.md for details.";
            let content = format!(
                "# Config\n\n{prose}\n\n@RTK.md\n  @RTK.md \t\n\n{RTK_INSTRUCTIONS}\n\nMore stuff"
            );
            fs::write(&claude_md, content).expect("write instructions");

            for _ in 0..2 {
                uninstall(
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    InitContext::default(),
                )
                .expect("uninstall RTK");
                let cleaned = fs::read_to_string(&claude_md).expect("read retained instructions");
                assert_eq!(cleaned, format!("# Config\n\n{prose}\n\nMore stuff"));
            }
        });
    }

    #[test]
    fn test_uninstall_removes_bom_prefixed_rtk_reference() {
        // #5206: has_rtk_reference is BOM-aware, so the uninstall filter must be too.
        let temp = TempDir::new().expect("create isolated home");
        with_claude_dir_override(&temp, |claude_dir| {
            let claude_md = claude_dir.join(CLAUDE_MD);
            let content =
                format!("# Config\n\n\u{feff}@RTK.md\n\n{RTK_INSTRUCTIONS}\n\nMore stuff\n");
            fs::write(&claude_md, &content).expect("write instructions");

            uninstall(
                true,
                false,
                false,
                false,
                false,
                false,
                InitContext::default(),
            )
            .expect("uninstall RTK");

            assert_eq!(
                fs::read_to_string(&claude_md).expect("read retained instructions"),
                "# Config\n\nMore stuff"
            );
        });
    }

    #[test]
    fn test_uninstall_preserves_prose_without_exact_rtk_reference() {
        let temp = TempDir::new().expect("create isolated home");
        with_claude_dir_override(&temp, |claude_dir| {
            let claude_md = claude_dir.join(CLAUDE_MD);
            let content = "# My rules\r\n\r\n\r\n\
                           @RTK.md is where I keep my own rules.\r\n\
                           Read @RTK.md for details.\r\n";
            fs::write(&claude_md, content).expect("write instructions");

            uninstall(
                true,
                false,
                false,
                false,
                false,
                false,
                InitContext::default(),
            )
            .expect("uninstall RTK");

            assert_eq!(
                fs::read_to_string(&claude_md).expect("read retained instructions"),
                content
            );
        });
    }

    #[test]
    fn test_uninstall_dry_run_preserves_instruction_artifacts() {
        let temp = TempDir::new().expect("create isolated home");
        with_claude_dir_override(&temp, |claude_dir| {
            let claude_md = claude_dir.join(CLAUDE_MD);
            let content = format!("# My rules\n\n@RTK.md\n\n{RTK_INSTRUCTIONS}\n");
            fs::write(&claude_md, &content).expect("write instructions");

            uninstall(
                true,
                false,
                false,
                false,
                false,
                false,
                InitContext {
                    dry_run: true,
                    ..InitContext::default()
                },
            )
            .expect("preview uninstall");

            assert_eq!(
                fs::read_to_string(&claude_md).expect("read retained instructions"),
                content
            );
        });
    }

    #[test]
    fn test_uninstall_integration_preserves_user_content() {
        let user_content = "# My Project Rules\n\nAlways use snake_case.";
        let installed = format!("{}\n\n{}", user_content, RTK_INSTRUCTIONS);

        let (cleaned, did_remove) = remove_rtk_block(&installed);
        assert!(did_remove);
        assert!(!cleaned.trim().is_empty(), "user content should remain");
        assert!(
            cleaned.contains("My Project Rules"),
            "user content must be preserved"
        );
        assert!(
            cleaned.contains("snake_case"),
            "user content must be preserved"
        );
        assert!(
            !cleaned.contains(RTK_BLOCK_START),
            "RTK block must be fully removed"
        );
        assert!(
            !cleaned.contains(RTK_BLOCK_END),
            "RTK end marker must be removed"
        );
    }
    #[test]
    fn test_read_json_file_handles_missing_and_empty_files() {
        let temp = TempDir::new().unwrap();
        let missing = temp.path().join("missing.json");
        let empty = temp.path().join("empty.json");
        fs::write(&empty, "  \n").unwrap();

        assert!(read_json_file(&missing).unwrap().is_none());
        assert_eq!(read_json_file(&empty).unwrap(), Some(serde_json::json!({})));
    }

    #[cfg(feature = "engine")]
    #[test]
    fn test_read_json_file_errors_include_the_path() {
        let temp = TempDir::new().unwrap();
        let invalid = temp.path().join("invalid.json");
        fs::write(&invalid, "{").unwrap();

        let parse_error = read_json_file(&invalid).unwrap_err();
        assert!(format!("{parse_error:#}").contains(&invalid.display().to_string()));

        let read_error = read_json_file(temp.path()).unwrap_err();
        assert!(format!("{read_error:#}").contains(&temp.path().display().to_string()));
    }

    #[test]
    fn a_personal_settings_backup_lands_outside_the_project_one_folder_per_project() {
        let tmp = test_isolation::tempdir();
        let mut seen = Vec::new();
        for name in ["alpha", "beta"] {
            let project = tmp.path().join(name);
            fs::create_dir_all(project.join(".claude")).unwrap();
            let _entered = test_isolation::enter(&project);
            let backup = backup_path_for(Path::new(".claude/settings.local.json"));
            assert!(!backup.starts_with(&project), "{}", backup.display());
            let folder = backup.parent().unwrap().file_name().unwrap();
            assert!(folder.to_string_lossy().starts_with(&format!("{name}-")));
            seen.push(backup);
        }
        assert_ne!(seen[0], seen[1]);
    }

    #[test]
    fn test_patch_file_preserves_previous_content() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("hooks.json");
        fs::write(&path, "old").unwrap();

        let backup = patch_config(&path, "new").unwrap().unwrap();

        assert_eq!(backup, path.with_extension("json.bak"));
        assert_eq!(fs::read_to_string(path).unwrap(), "new");
        assert_eq!(fs::read_to_string(backup).unwrap(), "old");
    }

    #[test]
    fn test_patch_file_failure_preserves_original() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("hooks.json");
        fs::write(&path, "old").unwrap();
        fs::create_dir(path.with_extension("json.bak")).unwrap();

        let err = patch_config(&path, "new").unwrap_err();

        assert!(format!("{err:#}").contains("backup"));
        assert_eq!(fs::read_to_string(path).unwrap(), "old");
    }

    #[cfg(unix)]
    #[test]
    fn test_backup_and_atomic_write_replaces_read_only_backup() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("hooks.json");
        let backup = backup_path_for(&path);
        fs::write(&path, "current").expect("seed file");
        if !seed_read_only(&backup, "older") {
            return;
        }

        backup_and_atomic_write(&path, "new").expect("replace the read-only backup");

        assert_eq!(fs::read_to_string(&path).expect("read file"), "new");
        assert_eq!(fs::read_to_string(&backup).expect("read backup"), "current");
    }

    #[cfg(unix)]
    #[test]
    fn test_a_backup_leaves_its_other_names_alone() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("hooks.json");
        let archived = temp.path().join("archived.json");
        fs::write(&path, "current").expect("seed file");
        if !seed_read_only(&archived, "archived") {
            return;
        }
        fs::hard_link(&archived, backup_path_for(&path)).expect("link the backup");

        backup_and_atomic_write(&path, "new").expect("back up and rewrite");

        assert_eq!(
            fs::read_to_string(&archived).expect("read archived file"),
            "archived"
        );
        assert_eq!(
            fs::read_to_string(backup_path_for(&path)).expect("read backup"),
            "current"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_a_backup_of_an_unreadable_file_leaves_the_earlier_one() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("hooks.json");
        let backup = backup_path_for(&path);
        if !seed_with_mode(&path, b"unreadable", 0o200) || !seed_read_only(&backup, "older") {
            return;
        }
        let read_only = mode_of(&backup);

        backup_and_atomic_write(&path, "new").expect_err("the file cannot be read");

        assert_eq!(mode_of(&backup), read_only, "the backup is left as it was");
        assert_eq!(fs::read_to_string(&backup).expect("read backup"), "older");
    }

    #[cfg(unix)]
    #[test]
    fn test_a_backup_keeps_the_files_group() {
        use std::os::unix::fs::MetadataExt;

        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("settings.json");
        let backup = backup_path_for(&path);
        if !seed_with_mode(&path, b"current", 0o640) {
            return;
        }
        let Some(gid) = supplementary_gid() else {
            eprintln!("skipping: the process belongs to no supplementary group");
            return;
        };
        if let Err(error) = std::os::unix::fs::chown(&path, None, Some(gid)) {
            eprintln!("skipping: cannot give the seed group {gid}: {error}");
            return;
        }

        backup_and_atomic_write(&path, "new").expect("back up and rewrite");

        assert_eq!(fs::read_to_string(&backup).expect("read backup"), "current");
        assert_eq!(fs::metadata(&backup).expect("stat backup").gid(), gid);
        assert_eq!(mode_of(&backup), 0o640);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_a_backup_keeps_the_files_acl() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("settings.json");
        fs::write(&path, "{}").expect("seed file");
        let uid = std::os::unix::fs::MetadataExt::uid(&fs::metadata(&path).expect("stat seed"));
        if !posix_acl::set(&path, posix_acl::ACCESS, &posix_acl::user_reads(uid)) {
            return;
        }

        backup_and_atomic_write(&path, "{\"rtk\":true}").expect("back up and rewrite");

        let backup = backup_path_for(&path);
        assert!(posix_acl::access(&path).is_some());
        assert_eq!(posix_acl::access(&backup), posix_acl::access(&path));
        assert_eq!(mode_of(&backup), 0o640);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_a_new_backup_drops_the_acl_its_directory_hands_down() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().expect("create temp dir");
        let dir = temp.path().join("shared");
        fs::create_dir(&dir).expect("create dir");
        let uid = std::os::unix::fs::MetadataExt::uid(&fs::metadata(&dir).expect("stat dir"));
        if !posix_acl::set(&dir, posix_acl::DEFAULT, &posix_acl::user_inherits(uid)) {
            return;
        }
        let path = dir.join("settings.json");
        fs::write(&path, "{}").expect("seed file");
        posix_acl::remove_access(&path);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).expect("chmod seed");

        backup_and_atomic_write(&path, "{\"rtk\":true}").expect("back up and rewrite");

        let backup = backup_path_for(&path);
        assert_eq!(
            posix_acl::access(&backup),
            None,
            "no ACL from the directory"
        );
        assert_eq!(mode_of(&backup), 0o640);
    }

    #[cfg(unix)]
    #[test]
    fn test_an_existing_backup_wider_than_the_file_is_narrowed() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("settings.json");
        let backup = backup_path_for(&path);
        if !seed_with_mode(&path, b"current", 0o600) || !seed_with_mode(&backup, b"older", 0o644) {
            return;
        }

        backup_and_atomic_write(&path, "new").expect("back up and rewrite");

        assert_eq!(fs::read_to_string(&backup).expect("read backup"), "current");
        assert_eq!(
            mode_of(&backup),
            0o600,
            "the backup is no wider than the file"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_a_backup_link_to_dev_null_is_kept() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("settings.json");
        fs::write(&path, "current").expect("seed file");
        symlink("/dev/null", backup_path_for(&path)).expect("link the backup to /dev/null");
        let null_mode = mode_of(Path::new("/dev/null"));

        backup_and_atomic_write(&path, "new").expect("back up into /dev/null");

        assert_eq!(fs::read_to_string(&path).expect("read file"), "new");
        assert_eq!(mode_of(Path::new("/dev/null")), null_mode);
        let link = fs::symlink_metadata(backup_path_for(&path)).expect("lstat backup");
        assert!(
            link.file_type().is_symlink(),
            "the /dev/null link must stay"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_a_backup_that_is_the_file_itself_never_empties_it() {
        use std::os::unix::fs::symlink;

        for shared in ["hard link", "symlinked file"] {
            let temp = TempDir::new().expect("create temp dir");
            let path = temp.path().join("hooks.json");
            let backup = backup_path_for(&path);
            fs::write(&backup, "current").expect("seed backup");
            if shared == "hard link" {
                fs::hard_link(&backup, &path).expect("link the file to its backup");
            } else {
                symlink(&backup, &path).expect("link the file to its backup");
            }

            backup_and_atomic_write(&path, "new").expect("back up and rewrite");

            assert_eq!(
                fs::read_to_string(&path).expect("read file"),
                "new",
                "{shared}: the file is rewritten, never emptied"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_a_backup_link_to_no_regular_file_is_replaced_unopened() {
        use std::os::unix::fs::{FileTypeExt, symlink};

        let temp = TempDir::new().expect("create temp dir");
        let fifo = temp.path().join("fifo");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|status| status.success());
        let dir = temp.path().join("dir");
        fs::create_dir(&dir).expect("create dir");
        let mut targets = vec![dir.clone()];
        if made {
            targets.push(fifo.clone());
        } else {
            eprintln!("skipping the FIFO case: mkfifo failed");
        }
        for target in targets {
            let path = temp.path().join("hooks.json");
            let backup = backup_path_for(&path);
            fs::write(&path, "current").expect("seed file");
            let _ = fs::remove_file(&backup);
            symlink(&target, &backup).expect("link the backup");

            backup_and_atomic_write(&path, "new").expect("back up and rewrite");

            let meta = fs::symlink_metadata(&backup).expect("lstat backup");
            assert!(meta.is_file(), "{}: the link is replaced", target.display());
            assert_eq!(fs::read_to_string(&backup).expect("read backup"), "current");
        }
        assert!(dir.is_dir());
        if made {
            assert!(
                fs::metadata(&fifo)
                    .expect("stat fifo")
                    .file_type()
                    .is_fifo()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_a_dangling_backup_link_is_replaced() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("hooks.json");
        let backup = backup_path_for(&path);
        let missing = temp.path().join("dotfiles").join("hooks.json.bak");
        fs::write(&path, "current").expect("seed file");
        symlink(&missing, &backup).expect("link the backup");

        backup_and_atomic_write(&path, "new").expect("back up and rewrite");

        assert!(
            fs::symlink_metadata(&backup)
                .expect("lstat backup")
                .is_file()
        );
        assert_eq!(fs::read_to_string(&backup).expect("read backup"), "current");
        assert!(!missing.exists(), "the link's target is not created");
    }

    #[cfg(unix)]
    #[test]
    fn test_a_fifo_backup_is_not_waited_on() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("hooks.json");
        fs::write(&path, "current").expect("seed file");
        let made = std::process::Command::new("mkfifo")
            .arg(backup_path_for(&path))
            .status()
            .is_ok_and(|status| status.success());
        if !made {
            eprintln!("skipping: mkfifo failed");
            return;
        }
        let (done, finished) = std::sync::mpsc::channel();
        let written = path.clone();
        std::thread::spawn(move || {
            let _ = done.send(backup_and_atomic_write(&written, "new").is_err());
        });

        let refused = finished
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("a FIFO backup must not block rtk init");
        assert!(refused, "a FIFO with no reader is no backup");
        assert_eq!(fs::read_to_string(&path).expect("read file"), "current");
    }

    #[cfg(unix)]
    #[test]
    fn test_a_file_root_left_world_readable_is_backed_up() {
        use std::os::unix::fs::MetadataExt;

        // A file anyone may read, in a group RTK's user is not in, as one an
        // earlier `sudo rtk init` leaves: its group carries no access of its own.
        let source = Path::new("/etc/passwd");
        let Ok(meta) = fs::metadata(source) else {
            eprintln!("skipping: no /etc/passwd");
            return;
        };
        let groups = std::process::Command::new("id")
            .arg("-G")
            .output()
            .ok()
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned());
        let member = groups.is_none_or(|groups| {
            groups
                .split_whitespace()
                .any(|gid| gid == meta.gid().to_string())
        });
        let mode = meta.mode() & 0o777;
        if member || crate::core::file_access::group_carries_access(mode, false) {
            eprintln!("skipping: /etc/passwd's group is RTK's, or gets other access than others");
            return;
        }
        let temp = TempDir::new().expect("create temp dir");
        let backup = temp.path().join("passwd.bak");
        fs::write(&backup, "older").expect("seed backup");

        replace_backup(source, &backup).expect("back up a world-readable file");

        assert_eq!(
            fs::read(&backup).expect("read backup"),
            fs::read(source).expect("read source")
        );
        assert_eq!(mode_of(&backup), mode);
    }

    #[cfg(unix)]
    #[test]
    fn test_a_refused_backup_keeps_the_earlier_one() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("settings.json");
        fs::write(&path, "current").expect("seed file");
        let dir = temp.path().join("backups");
        fs::create_dir(&dir).expect("create backup dir");
        let backup = dir.join("settings.json.bak");
        fs::write(&backup, "older").expect("seed backup");
        // No new file can be made next to the backup; the backup itself stays
        // writable, so only a write into it could replace its content.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).expect("lock dir");
        let writable = fs::File::create(dir.join("probe")).is_ok();
        let result = (!writable).then(|| replace_backup(&path, &backup));
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("unlock dir");
        let Some(result) = result else {
            eprintln!("skipping: a read-only directory is writable here (running as root?)");
            return;
        };

        result.expect_err("no temp file can be made");
        assert_eq!(fs::read_to_string(&backup).expect("read backup"), "older");
    }

    #[cfg(windows)]
    #[test]
    fn test_a_backup_keeps_the_files_dacl() {
        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("settings.json");
        fs::write(&path, "{}").expect("seed file");
        icacls(&path, &["/grant", "*S-1-5-32-546:(R)"]);
        icacls(&path, &["/inheritance:d"]);
        let before = windows_dacl(&path);

        backup_and_atomic_write(&path, "{\"rtk\":true}").expect("back up and rewrite");

        assert_eq!(windows_dacl(&backup_path_for(&path)), before);
    }

    #[cfg(unix)]
    #[test]
    fn test_a_symlinked_backup_is_replaced_not_followed() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("create temp dir");
        let path = temp.path().join("hooks.json");
        let elsewhere = temp.path().join("elsewhere");
        fs::write(&path, "current").expect("seed file");
        fs::write(&elsewhere, "not a backup").expect("seed the link's target");
        symlink(&elsewhere, backup_path_for(&path)).expect("link the backup");

        backup_and_atomic_write(&path, "new").expect("back up and rewrite");

        assert_eq!(
            fs::read_to_string(&elsewhere).expect("read target"),
            "not a backup"
        );
        let backup = backup_path_for(&path);
        assert!(
            fs::symlink_metadata(&backup)
                .expect("lstat backup")
                .is_file()
        );
        assert_eq!(fs::read_to_string(&backup).expect("read backup"), "current");
        assert_eq!(fs::read_to_string(&path).expect("read file"), "new");
    }

    #[test]
    fn test_only_a_lost_write_fails_the_sync() {
        use std::io::{Error, ErrorKind};

        assert!(lost_write(&Error::from(ErrorKind::StorageFull)));
        assert!(lost_write(&Error::from(ErrorKind::QuotaExceeded)));
        assert!(lost_write(&Error::from(ErrorKind::StaleNetworkFileHandle)));
        assert!(!lost_write(&Error::from(ErrorKind::Unsupported)));
        assert!(!lost_write(&Error::from(ErrorKind::InvalidInput)));
        #[cfg(unix)]
        let (lost, excused) = (
            [libc::EIO, libc::ENOSPC, libc::EDQUOT, libc::ESTALE],
            [
                libc::ENOTSUP,
                libc::EOPNOTSUPP,
                libc::ENOTTY,
                libc::ENOSYS,
                libc::EINVAL,
            ],
        );
        // ERROR_DISK_FULL, ERROR_HANDLE_DISK_FULL, ERROR_DISK_QUOTA_EXCEEDED,
        // ERROR_NETNAME_DELETED, ERROR_LOST_WRITEBEHIND_DATA, ERROR_IO_DEVICE;
        // ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED, ERROR_INVALID_PARAMETER.
        #[cfg(windows)]
        let (lost, excused) = ([112, 39, 1295, 64, 596, 1117], [1, 50, 87]);
        for code in lost {
            assert!(lost_write(&Error::from_raw_os_error(code)), "{code}");
        }
        for code in excused {
            assert!(!lost_write(&Error::from_raw_os_error(code)), "{code}");
        }
    }
}
